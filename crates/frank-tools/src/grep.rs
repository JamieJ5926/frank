//! The `grep` tool: content search with match lines, context lines, and pi's notices.
//! Port of a reference harness's grep tool at a pinned commit. Pi runs `rg --json --line-number
//! --hidden`; this runs the same libraries in process: `ignore` walks (hidden entries listed,
//! ignore files honored), `grep-regex` compiles the pattern and `grep-searcher`
//! reads lines and detects binary files. Cut: pluggable operations (no remote caller in M1) and
//! the `--json` stream.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use anyhow::{Context, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkBuilder;
use ignore::overrides::{Override, OverrideBuilder};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::find::{GITIGNORE_DESCRIPTION, GitIgnore};
use frank_sandbox::Sandbox;
use frank_tool_api::output::Notices;
use frank_tool_api::spill::{Spill, SpillConfig};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::{format_size, truncate_line};
use frank_fs::path_utils::resolve_to_cwd;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("grep");

use crate::addr::{self, AddrCtx, AddrSources, Split};
use crate::device::Devices;
use crate::env::{AddrScheme, Config, Entry, Env, Refuser};
use crate::jobs::Jobs;
use crate::read::split_read_semicolon;
use crate::walk_limit::{Deadline, WalkLimit, record_wait};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};
use frank_tool_api::doc_lookup::DocLookup;

/// Held while a file with a line over `grepHeapLimitBytes` is searched again with no limit, so
/// the process holds at most one such line buffer.
static OVERSIZE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The size grep-searcher's line buffer starts at. A searcher limited to this never grows, so it
/// carries no buffer size from one file to the next.
const SEARCHER_BUFFER_BYTES: usize = 64 * 1024;

/// Files a read-ahead helper is given in one job, so one wakeup answers several files.
const PREFETCH_BATCH: usize = 8;

/// The largest file a helper reads ahead; a larger file is read by the search itself, through its budget.
const PREFETCH_MAX_BYTES: usize = 256 * 1024;

/// The most unreadable paths a result names.
const UNREADABLE_NAMED: usize = 3;

const GREP_SNIPPET: &str = "Search file contents for patterns (respects .gitignore), with mode `count` for match counts or `filesWithMatches` for only matching files. For a known symbol or literal use this before bash; use find with a plain-language query when you do not know where the code lives.";

/// The line `jobs` lists a background search by: the pattern and where it searched.
fn task_command(args: &JsonObject) -> String {
    let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
    match args.get("path").and_then(Value::as_str) {
        Some(path) => format!("grep {pattern} in {path}"),
        None => format!("grep {pattern}"),
    }
}

/// The pattern when it is a plain literal, which a card can highlight; `None` for a regex.
fn literal_needle(pattern: &str) -> Option<&str> {
    const META: &[char] = &[
        '.', '*', '+', '?', '(', ')', '[', ']', '{', '}', '|', '^', '$', '\\',
    ];
    (!pattern.is_empty() && !pattern.contains(META)).then_some(pattern)
}

/// `ignore` strips a leading `./` from each path it walks but not from the glob, so `./src/*.rs`
/// and `!./src/*.rs` would match nothing. The `!` of an exclusion stays in front. A glob
/// that is only `./` stays whole: an empty glob filters nothing. This is not find's
/// `drop_leading_dot_slash`, which maps `.` to the empty pattern.
fn drop_leading_dot_slash(glob: &str) -> Cow<'_, str> {
    let body = glob.strip_prefix('!').unwrap_or(glob);
    let rest = body.trim_start_matches("./");
    if rest.is_empty() || rest.len() == body.len() {
        return Cow::Borrowed(glob);
    }
    if body.len() == glob.len() {
        Cow::Borrowed(rest)
    } else {
        Cow::Owned(format!("!{rest}"))
    }
}

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: true,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    let services = &env.host.services;
    Ok(Some(ToolDefinition {
        tool: Box::new(
            GrepTool::new(
                env.cwd,
                env.limits,
                env.config,
                env.scratch_dir,
                env.text.common.aborted.clone(),
                env.sandbox,
                crate::env::refuser(env.host),
            )
            .with_jobs(
                env.host.services.jobs.clone(),
                env.async_threshold_secs,
                env.jobs_active,
                env.lane_without_yield,
            )
            .with_addresses(
                AddrSources::new(env.agent_dir)
                    .with_cwd(env.cwd)
                    .with_jobs(services.jobs.clone()),
                services.schemes.clone(),
                services.docs.clone(),
                Rc::clone(&services.devices),
                env.local_root,
            ),
        ),
        prompt_snippet: Some(GREP_SNIPPET),
    }))
}

#[derive(Clone)]
pub struct GrepTool {
    /// What a search reads. Its search runs on a blocking thread that gets a copy of it, so it holds
    /// no `Rc`; the address sources below stay on the async side.
    core: GrepCore,
    /// Built once: the description carries the configured limits, and `definition` returns a
    /// reference.
    definition: Tool,
    /// Refuses a relative path that escapes the working directory.
    sandbox: Sandbox,
    /// The address schemes a `path` may name, set by `with_addresses`. `None` leaves an address with
    /// no sources to read it through.
    addresses: Option<Addresses>,
    /// The run's job registry and the `bash.asyncThresholdSecs` window. A search that outlives the
    /// window moves to a background job, as a bash command does, so a slow tree never holds the
    /// agent's turn: `jobs` reads the job and its result arrives as a message. `None` keeps every
    /// search in the call, for a tool built outside a run.
    jobs: Option<Arc<Jobs>>,
    async_threshold_secs: f64,
    jobs_active: bool,
    lane_without_yield: bool,
}

/// What a search reads: the working directory, the limits, the spill, the walk limit, the text a
/// cancelled search fails with and the session index. It holds no `Rc`, so it can move to a
/// blocking thread.
#[derive(Clone)]
struct GrepCore {
    cwd: PathBuf,
    limits: ToolLimits,
    /// Most bytes one call reads from files, `tools.grepMaxReadBytes`.
    max_read_bytes: NonZeroUsize,
    walk_limit: WalkLimit,
    spill: Arc<Spill>,
    /// The text a cancelled search fails with, from the text table.
    aborted: String,
    /// The session index; its database and sidecars are kept out of the walks.
    index: Option<Refuser>,
}

/// The address sources `read` builds from the same run: the schemes a `path` names, and what they
/// read through.
#[derive(Clone)]
struct Addresses {
    sources: AddrSources,
    schemes: Vec<Rc<dyn AddrScheme>>,
    docs: Option<Rc<dyn DocLookup>>,
    devices: Rc<Devices>,
    local_root: PathBuf,
}

impl GrepTool {
    pub fn new(
        cwd: &Path,
        limits: ToolLimits,
        config: &Config,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
        index: Option<Refuser>,
    ) -> Self {
        let bash = &config.bash;
        Self {
            core: GrepCore {
                cwd: cwd.to_path_buf(),
                max_read_bytes: config.tools.grep_max_read_bytes,
                walk_limit: WalkLimit::new(&config.tools),
                spill: Arc::new(Spill::new(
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
                )),
                limits,
                aborted,
                index,
            },
            definition: definition(limits),
            sandbox: sandbox.clone(),
            addresses: None,
            jobs: None,
            async_threshold_secs: 0.0,
            jobs_active: false,
            lane_without_yield: false,
        }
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

    /// The address schemes a `path` may name, with the sources they read through. `read` builds these
    /// from the same run.
    pub fn with_addresses(
        mut self,
        sources: AddrSources,
        schemes: Vec<Rc<dyn AddrScheme>>,
        docs: Option<Rc<dyn DocLookup>>,
        devices: Rc<Devices>,
        local_root: &Path,
    ) -> Self {
        self.addresses = Some(Addresses {
            sources,
            schemes,
            docs,
            devices,
            local_root: local_root.to_path_buf(),
        });
        self
    }
}

impl GrepCore {
    /// `helpers` are the extra walk slots a walking search reads ahead with; a search that names only
    /// files takes none.
    fn search(
        &self,
        args: &JsonObject,
        roots: &Roots,
        cancel: &CancellationToken,
        helpers: Vec<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<AgentToolResult> {
        let pattern = args
            .get("pattern")
            .and_then(Value::as_str)
            .context("`pattern` must be a string")?;
        let glob = args.get("glob").and_then(Value::as_str);
        let flag =
            |key: &str, default: bool| args.get(key).and_then(Value::as_bool).unwrap_or(default);
        let number = |key: &str| args.get(key).and_then(Value::as_f64).map(|n| n as usize);
        let mode = Mode::from_args(args)?;
        let context = match mode {
            Mode::Content => number("context")
                .unwrap_or(self.limits.grep_default_context)
                .min(self.limits.grep_max_context),
            Mode::Count | Mode::FilesWithMatches => 0,
        };
        let max_line = self.limits.grep_max_line_length;
        let limit = number("limit").unwrap_or(self.limits.grep_limit).max(1);
        let skip = match args.get("skip") {
            None => 0,
            Some(value) => match value.as_f64() {
                Some(n) if n >= 0.0 && n.fract() == 0.0 => n as usize,
                _ => bail!("skip must be a whole number of at least 0, got {value}"),
            },
        };
        // `case` is not in the schema, so the agent loop leaves the string "false" uncoerced.
        let ignore_case = flag("ignoreCase", false)
            || !flag("case", true)
            || args.get("case").and_then(Value::as_str) == Some("false");
        let gitignore = GitIgnore::from_args(args);

        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(ignore_case)
            .fixed_strings(flag("literal", false))
            .multi_line(true)
            // Lets `$` match before `\r\n`. `crlf` also sets a CRLF terminator, so the newline
            // one is set after it.
            .crlf(true)
            .line_terminator(Some(b'\n'))
            .ban_byte(Some(0))
            .build(pattern)?;
        let overrides = match glob {
            Some(glob) => {
                // rg anchors `--glob` patterns to its working directory, not the search path.
                let mut overrides = OverrideBuilder::new(&self.cwd);
                overrides.add(&drop_leading_dot_slash(glob))?;
                Some(overrides.build()?)
            }
            None => None,
        };

        // rg quits on a NUL byte in a file it found by walking, and converts NULs to line breaks
        // in a file it was handed.
        let heap_limit = self.limits.grep_heap_limit_bytes.get();
        // A grown buffer changes how much of a later file is matched before its NUL byte, so the
        // searchers shared across files must not grow.
        let shared_heap_limit = Some(heap_limit.min(SEARCHER_BUFFER_BYTES));
        let mut scan = Scan {
            matcher: &matcher,
            mode,
            context,
            max_line,
            heap_limit,
            walked: build_searcher(context, BinaryDetection::quit(0), shared_heap_limit),
            named: build_searcher(context, BinaryDetection::convert(0), shared_heap_limit),
            cancel,
            aborted: &self.aborted,
            page: Page::new(skip, limit),
            hits: Vec::new(),
            errors: Vec::new(),
            budget: ReadBudget {
                left: self.max_read_bytes.get(),
                cut: false,
                files: 0,
                deadline: self.walk_limit.deadline(),
                expired: false,
            },
        };
        // How many of the roots were searched to their end: the found roots first, then the text.
        // The helpers read walked files ahead of the walk, and are told to stop when it ends.
        let stop = &AtomicBool::new(false);
        let mut searched_roots = std::thread::scope(|threads| {
            let mut readers = Vec::with_capacity(helpers.len());
            for permit in helpers {
                let (jobs_tx, jobs_rx) = mpsc::channel();
                let (results_tx, results_rx) = mpsc::channel();
                let (recycle_tx, recycle_rx) = mpsc::channel();
                threads
                    .spawn(move || prefetch_worker(permit, jobs_rx, results_tx, recycle_rx, stop));
                readers.push((jobs_tx, results_rx, recycle_tx));
            }
            let searched =
                self.walk_found(&mut scan, roots, gitignore, overrides.as_ref(), &readers);
            // Set however the walk ended, so a helper skips the files still queued to it.
            stop.store(true, Ordering::Relaxed);
            searched
        })?;
        for text in &roots.text {
            if scan.page.is_full() || scan.budget.cut {
                break;
            }
            scan.text(text)?;
            if !scan.page.is_full() && !scan.budget.cut {
                searched_roots += 1;
            }
        }
        let Scan {
            page,
            hits,
            errors,
            budget,
            ..
        } = scan;
        let full = page.is_full();
        // A match `skip` paged past is still a match.
        let found = !page.kept.is_empty() || page.to_skip < skip || !hits.is_empty();
        // With no match, an unread path fails the call: absence was not proved. A search stopped
        // at the read limit claims only the part it searched.
        if !found && !budget.cut && !errors.is_empty() {
            let missing = self.missing_note(roots);
            let messages: Vec<&str> = missing
                .as_deref()
                .into_iter()
                .chain(errors.iter().map(|(_, message)| message.as_str()))
                .collect();
            bail!("{}", messages.join("\n"));
        }
        let unread: &[_] = if found { &errors } else { &[] };
        if mode != Mode::Content {
            return Ok(self.list_hits(roots, mode, &hits, skip, limit, &budget, unread));
        }

        let matches = page.kept;
        let mut notices = Notices::default();
        if matches.is_empty() {
            self.note_unreadable(&mut notices, roots, unread);
            return Ok(self.no_matches(roots, notices, &budget));
        }

        let mut lines_truncated = false;
        let mut output_lines: Vec<String> = Vec::new();
        // The page ends before the match that would pass maxBytes, so `skip` carries on at it.
        let mut shown = 0;
        for found in &matches {
            let before = output_lines.len();
            let relative = self.relative(roots, &found.path, found.display.as_deref());
            let cut = if context == 0 {
                output_lines.push(format!(
                    "{relative}:{}: {}",
                    found.line.number, found.line.text
                ));
                found.line.cut
            } else {
                // The first block is whole, so the spill file holds its match line.
                let block_budget = if shown == 0 {
                    usize::MAX
                } else {
                    self.limits.max_bytes
                };
                format_block(
                    &found.window,
                    found.line.number,
                    &relative,
                    block_budget,
                    &mut output_lines,
                )
            };
            // A first match that is too large alone stays, and the truncation below cuts it.
            if shown > 0 && joined_len(&output_lines) > self.limits.max_bytes {
                output_lines.truncate(before);
                break;
            }
            lines_truncated |= cut;
            shown += 1;
        }

        if shown < matches.len() {
            let unsearched: Vec<String> = roots
                .found
                .iter()
                .map(|root| self.root_name(root))
                .chain(roots.text.iter().map(|text| text.display.clone()))
                .skip(searched_roots)
                .collect();
            let match_word = if shown == 1 { "match" } else { "matches" };
            let mut note = format!(
                "{} limit reached after {shown} {match_word}, so more matches exist. Repeat the same call with skip={} to carry on",
                format_size(self.limits.max_bytes),
                skip.saturating_add(shown)
            );
            if !unsearched.is_empty() {
                note.push_str(&format!(
                    ". Not searched to the end: {}",
                    unsearched.join(", ")
                ));
            }
            notices.add(note, "sizeLimitReached", json!(self.limits.max_bytes));
        } else if full {
            notices.add(
                format!(
                    "{limit} matches limit reached. Use limit={} for more, or refine pattern",
                    limit.saturating_mul(self.limits.limit_hint_multiplier)
                ),
                "matchLimitReached",
                json!(limit),
            );
        }
        self.note_missing(&mut notices, roots);
        self.note_unreadable(&mut notices, roots, unread);
        self.note_read_limit(&mut notices, &budget);
        let output = notices.truncate_bytes(&output_lines.join("\n"), self.limits, &self.spill);
        if lines_truncated {
            notices.add(
                format!(
                    "Some lines truncated to {max_line} chars. Use read tool to see full lines"
                ),
                "linesTruncated",
                json!(true),
            );
        }
        let mut result = notices.into_result(output);
        if !ignore_case && literal_needle(pattern).is_some() {
            result.details.get_or_insert_with(|| json!({}))["highlight"] = json!(pattern);
        }
        Ok(result)
    }

    /// Walks the found roots in order and searches each file the walk yields, in walk order. Files go
    /// to the helpers in chunks of `PREFETCH_BATCH`, so a helper reads them while the search is still on
    /// the files before them; with no helper, the search reads each file itself. Returns how many roots
    /// were searched to their end.
    fn walk_found(
        &self,
        scan: &mut Scan<'_>,
        roots: &Roots,
        gitignore: GitIgnore,
        overrides: Option<&Override>,
        readers: &[Helper],
    ) -> Result<usize> {
        // Without a helper, one item is pulled and consumed at a time, so files open one by one.
        let window = if readers.is_empty() {
            1
        } else {
            (readers.len() + 1) * PREFETCH_BATCH
        };
        let mut searched_roots = 0;
        for root in &roots.found {
            if scan.page.is_full() || scan.budget.cut {
                break;
            }
            if crate::env::holds(self.index.as_ref(), &root.path) {
                bail!(
                    "`{}` is the session index database; grep does not search it",
                    root.path.display()
                );
            }
            let mut walk = WalkBuilder::new(&root.path);
            walk.hidden(false)
                .add_custom_ignore_filename(".rgignore")
                .sort_by_file_name(|a, b| a.cmp(b));
            gitignore.apply(&mut walk, &root.path);
            let refused = crate::env::walk_holds(self.index.as_ref());
            walk.filter_entry(move |entry| !refused(crate::env::walk_entry(entry)));
            if let Some(overrides) = overrides {
                walk.overrides(overrides.clone());
            }
            let mut walked = walk.build().fuse();
            let mut pending: VecDeque<Walked> = VecDeque::new();
            // The chunk being filled and the number of the next chunk to send; chunk `c` goes to
            // helper `c % readers.len()`.
            let mut open_chunk: Vec<PathBuf> = Vec::new();
            let mut next_chunk = 0;
            // The answers to the chunk last received, with that chunk's number.
            let mut loaded: (usize, Vec<Prefetched>) = (usize::MAX, Vec::new());
            loop {
                // Pulls walk entries until `window` are pending, batching each file into its chunk.
                let mut exhausted = false;
                while pending.len() < window {
                    let Some(entry) = walked.next() else {
                        exhausted = true;
                        break;
                    };
                    let item = match entry {
                        Ok(entry) if entry.file_type().is_some_and(|kind| kind.is_file()) => {
                            let path = entry.path().to_path_buf();
                            let named = entry.depth() == 0;
                            let display = self.entry_display(roots, root, entry.path());
                            if readers.is_empty() {
                                Walked::File {
                                    chunk: 0,
                                    slot: 0,
                                    path,
                                    named,
                                    display,
                                }
                            } else {
                                let chunk = next_chunk;
                                let slot = open_chunk.len();
                                open_chunk.push(path.clone());
                                if open_chunk.len() == PREFETCH_BATCH {
                                    send_chunk(readers, &mut next_chunk, &mut open_chunk);
                                }
                                Walked::File {
                                    chunk,
                                    slot,
                                    path,
                                    named,
                                    display,
                                }
                            }
                        }
                        Ok(_) => Walked::Other,
                        Err(error) => Walked::Error(error),
                    };
                    pending.push_back(item);
                }
                // The walk's last files go out as a short chunk. A file is consumed only once its
                // chunk has gone out, so an open chunk goes out before the search waits on its files.
                let front_open = match pending.front() {
                    Some(Walked::File { chunk, .. }) => *chunk == next_chunk,
                    _ => false,
                };
                if !open_chunk.is_empty() && (exhausted || front_open) {
                    send_chunk(readers, &mut next_chunk, &mut open_chunk);
                }
                let Some(item) = pending.pop_front() else {
                    break;
                };
                if scan.cancel.is_cancelled() {
                    bail!(self.aborted.clone());
                }
                if scan.budget.expire() {
                    break;
                }
                match item {
                    Walked::Other => {}
                    Walked::Error(error) => {
                        scan.errors
                            .push((error_path(&error).map(Path::to_path_buf), error.to_string()));
                    }
                    Walked::File {
                        chunk,
                        slot,
                        path,
                        named,
                        display,
                    } => {
                        let prefetched = if readers.is_empty() {
                            Prefetched::Skip
                        } else {
                            if loaded.0 != chunk {
                                let (_, results, _) = &readers[chunk % readers.len()];
                                let answers = results
                                    .recv()
                                    .expect("a read-ahead helper answers every chunk sent to it");
                                loaded = (chunk, answers);
                            }
                            std::mem::replace(&mut loaded.1[slot], Prefetched::Skip)
                        };
                        scan.file_prefetched(&path, named, display, &prefetched)?;
                        if let Some(buf) = prefetched.into_buffer() {
                            // Only a helper's read has a buffer, so `readers` is not empty here.
                            let _ = readers[chunk % readers.len()].2.send(buf);
                        }
                        if scan.page.is_full() || scan.budget.cut {
                            break;
                        }
                    }
                }
            }
            if !scan.page.is_full() && !scan.budget.cut {
                searched_roots += 1;
            }
        }
        Ok(searched_roots)
    }

    /// The `count` and `filesWithMatches` output: each file's matching-line count and the total, or
    /// the paths of the files with a match, paged by `skip` and `limit`.
    fn list_hits(
        &self,
        roots: &Roots,
        mode: Mode,
        hits: &[(String, u64)],
        skip: usize,
        limit: usize,
        budget: &ReadBudget,
        unread: &[(Option<PathBuf>, String)],
    ) -> AgentToolResult {
        let mut notices = Notices::default();
        if hits.is_empty() {
            return self.no_matches(roots, notices, budget);
        }
        let rows: Vec<String> = if mode == Mode::Count {
            let total: u64 = hits.iter().map(|(_, count)| count).sum();
            let match_word = if total == 1 { "match" } else { "matches" };
            let file_word = if hits.len() == 1 { "file" } else { "files" };
            std::iter::once(format!(
                "{total} {match_word} in {} {file_word}",
                hits.len()
            ))
            .chain(
                hits.iter()
                    .map(|(name, count)| format!("{name}:{count}")),
            )
            .collect()
        } else {
            if hits.len().saturating_sub(skip) > limit {
                notices.add(
                    format!(
                        "{limit} files limit reached. Use limit={} for more, or refine pattern",
                        limit.saturating_mul(self.limits.limit_hint_multiplier)
                    ),
                    "fileLimitReached",
                    json!(limit),
                );
            }
            hits.iter()
                .skip(skip)
                .take(limit)
                .map(|(name, _)| name.clone())
                .collect()
        };
        self.note_unreadable(&mut notices, roots, unread);
        if rows.is_empty() {
            return self.no_matches(roots, notices, budget);
        }
        self.note_missing(&mut notices, roots);
        self.note_read_limit(&mut notices, budget);
        let output = notices.truncate_bytes(&rows.join("\n"), self.limits, &self.spill);
        notices.into_result(output)
    }

    /// A root as the notes name it: an address as the call wrote it, a file or directory by its
    /// cwd-relative name.
    fn root_name(&self, root: &Root) -> String {
        if root.address {
            return root.display.clone();
        }
        match display_path(&self.cwd, &root.path) {
            name if name.is_empty() => ".".to_owned(),
            name => name,
        }
    }

    /// The name a match from `root` at `path` shows: its address for an address root, the file's
    /// name for a plain root. Captured when the source is searched, so another root naming the same
    /// file cannot relabel it.
    fn entry_display(&self, roots: &Roots, root: &Root, path: &Path) -> String {
        if root.address {
            return match path.strip_prefix(&root.path) {
                Ok(rest) if root.is_dir => format!("{}/{}", root.display, posix_components(rest)),
                _ => root.display.clone(),
            };
        }
        self.plain_display(roots, path)
    }

    /// How a plain path is shown, exactly as before addresses were supported.
    fn plain_display(&self, roots: &Roots, path: &Path) -> String {
        match roots.found.as_slice() {
            // A list cut to one root by missing paths keeps the list's cwd-relative names.
            [root] if roots.missing.is_empty() && roots.text.is_empty() && !root.address => {
                format_path(&root.path, path, root.is_dir)
            }
            _ => display_path(&self.cwd, path),
        }
    }

    /// `path` as an unread-path note shows it.
    fn relative(&self, roots: &Roots, path: &Path, display: Option<&str>) -> String {
        if let Some(display) = display {
            return display.to_owned();
        }
        self.plain_display(roots, path)
    }

    /// Names the listed paths that do not exist, so were not searched, when there are any.
    fn missing_note(&self, roots: &Roots) -> Option<String> {
        if roots.missing.is_empty() {
            return None;
        }
        Some(format!(
            "Path not found, not searched: {}",
            roots.missing.join(", ")
        ))
    }

    /// Adds [`Self::missing_note`] to the footer of a result with rows.
    fn note_missing(&self, notices: &mut Notices, roots: &Roots) {
        if let Some(note) = self.missing_note(roots) {
            notices.add(note, "missingPaths", json!(roots.missing.len()));
        }
    }

    /// Says how many paths could not be read and names the first of them, when there are any.
    fn note_unreadable(
        &self,
        notices: &mut Notices,
        roots: &Roots,
        unread: &[(Option<PathBuf>, String)],
    ) {
        if unread.is_empty() {
            return;
        }
        let count = unread.len();
        let path_word = if count == 1 { "path" } else { "paths" };
        let names: Vec<String> = unread
            .iter()
            .filter_map(|(path, _)| path.as_deref())
            .take(UNREADABLE_NAMED)
            .map(|path| self.relative(roots, path, None))
            .collect();
        let named = if names.is_empty() {
            String::new()
        } else {
            format!(" (first: {})", names.join(", "))
        };
        notices.add(
            format!("Could not read {count} {path_word}{named}, so results may be partial"),
            "unreadablePaths",
            json!(count),
        );
    }

    /// Says that the read limit or the walk deadline stopped the search, when one did.
    fn note_read_limit(&self, notices: &mut Notices, budget: &ReadBudget) {
        if !budget.cut {
            return;
        }
        if budget.expired {
            self.walk_limit.note(notices, "Narrow the path or glob");
            return;
        }
        let max = self.max_read_bytes.get();
        let files = budget.files;
        let file_word = if files == 1 { "file" } else { "files" };
        notices.add(
            format!(
                "Read limit tools.grepMaxReadBytes reached after searching {} in {files} {file_word}, so results are partial. Narrow the path or glob",
                format_size(max)
            ),
            "readLimitReached",
            json!(max),
        );
    }

    /// The result of a search with no row to show. A search the read limit or the deadline stopped
    /// has only seen part of the files, and says so. Missing paths are named first: absence there
    /// was not shown.
    fn no_matches(
        &self,
        roots: &Roots,
        mut notices: Notices,
        budget: &ReadBudget,
    ) -> AgentToolResult {
        self.note_read_limit(&mut notices, budget);
        let text = if budget.cut {
            "No matches found in the part searched"
        } else {
            "No matches found"
        };
        let text = match self.missing_note(roots) {
            Some(note) => format!("{note}\n{text}"),
            None => text.to_owned(),
        };
        notices.into_result(text)
    }
}

impl GrepTool {
    /// What one piece of `path` is: an address, read through the schemes this tool was built with, or
    /// a file path. A tool with no address sources reads an address through no schemes.
    fn classify(&self, piece: &str) -> Result<Split> {
        // No `scheme://` means a plain path: it must not go through the read selector parser,
        // so a literal filename like `sample.txt:0` stays a path.
        if addr::scheme_of(piece).is_none() {
            return Ok(Split::File {
                path: piece.to_owned(),
                selector: None,
            });
        }
        match self.addresses.as_ref() {
            Some(addresses) => addr::split(piece, addresses.docs.is_some(), &addresses.schemes),
            None => addr::split(piece, false, &[]),
        }
    }

    /// The pieces of a `path` argument, each one admitted by the sandbox. An existing plain path or a
    /// whitespace-free address wins whole. Otherwise it is a `;`
    /// list, split as `read` splits one when an address is listed (or on plain `;` otherwise). Plain
    /// entries split on spaces when at most one word names no path, so `crates/a crates/b` searches
    /// both; address entries split only when every word names a root. A plain entry that does not
    /// split on spaces splits on commas, and each comma part is split on spaces the same way, so
    /// `x.rs,c d.txt` searches both while a real file named `a,b.rs` stays one path.
    fn pieces(&self, path: &str) -> Result<Vec<String>> {
        // A whitespace-containing address stays whole unless every word names a root; then the words
        // are a list, as in `skill://blast-radius plain.txt`. Classification itself does no scheme I/O.
        let is_address = |piece: &str| {
            !piece.chars().any(char::is_whitespace)
                && matches!(self.classify(piece), Ok(Split::Address { .. }))
        };
        let names_a_path = |piece: &str| -> Result<bool> {
            if is_address(piece) {
                return Ok(true);
            }
            self.sandbox.check(piece)?;
            Ok(resolve_to_cwd(piece, &self.core.cwd)?.exists())
        };
        let read_listed = split_read_semicolon(path);
        let listed: Vec<String> = if read_listed
            .iter()
            .any(|part| addr::scheme_of(part.trim()).is_some())
        {
            read_listed
        } else {
            path.split(';')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let names_whole = if is_address(path) {
            listed.len() == 1 && listed[0] == path
        } else {
            names_a_path(path)?
        };
        if names_whole {
            return Ok(vec![path.to_owned()]);
        }
        let mut pieces: Vec<String> = Vec::new();
        for entry in listed
            .into_iter()
            .map(|entry| entry.trim().to_owned())
            .filter(|entry| !entry.is_empty())
        {
            if names_a_path(entry.as_str())? {
                pieces.push(entry);
                continue;
            }
            let address_entry = matches!(self.classify(entry.as_str()), Ok(Split::Address { .. }));
            let words: Vec<String> = entry.split_whitespace().map(str::to_owned).collect();
            let mut unnamed = 0;
            for word in &words {
                // Two words that name nothing read as one path holding spaces.
                if unnamed > 1 {
                    break;
                }
                if !names_a_path(word.as_str())? {
                    unnamed += 1;
                }
            }
            let enough_named = if address_entry {
                unnamed == 0
            } else {
                unnamed <= 1
            };
            // An address, or a plain entry with no comma, splits as origin/main does.
            if address_entry || !entry.contains(',') {
                if words.len() > 1 && enough_named {
                    pieces.extend(words);
                } else {
                    pieces.push(entry);
                }
                continue;
            }
            // A plain entry with commas: when every space word names a path (`a,b.rs x.rs`), those words
            // are the paths; otherwise each comma part is a path, or a list split on spaces as above.
            if words.len() > 1 && unnamed == 0 {
                pieces.extend(words);
                continue;
            }
            let parts: Vec<&str> = entry
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect();
            let mut next = 0;
            while next < parts.len() {
                // The longest run of comma parts that names one path: a real file name can hold a comma.
                let mut run = None;
                for end in (next..parts.len()).rev() {
                    let candidate = parts[next..=end].join(",");
                    if names_a_path(candidate.as_str())? {
                        run = Some((end, candidate));
                        break;
                    }
                }
                if let Some((end, candidate)) = run {
                    pieces.push(candidate);
                    next = end + 1;
                    continue;
                }
                let part = parts[next];
                next += 1;
                let part_words: Vec<String> = part.split_whitespace().map(str::to_owned).collect();
                let mut part_unnamed = 0;
                for word in &part_words {
                    // Two words that name nothing read as one path holding spaces.
                    if part_unnamed > 1 {
                        break;
                    }
                    if !names_a_path(word.as_str())? {
                        part_unnamed += 1;
                    }
                }
                if part_words.len() > 1 && part_unnamed <= 1 {
                    pieces.extend(part_words);
                } else {
                    pieces.push(part.to_owned());
                }
            }
        }
        if pieces.is_empty() {
            pieces.push(path.to_owned());
        }
        Ok(pieces)
    }

    /// The roots `path` names, each resolved once. An address names a file through its scheme, or text
    /// the scheme reads.
    /// A plain path names a file on disk. A listed path that names nothing is kept in `missing`, so
    /// the call says what was not searched. A single address keeps its resolution error.
    async fn resolve_roots(&self, path: &str, cancel: &CancellationToken) -> Result<Roots> {
        let mut roots = Roots {
            found: Vec::new(),
            missing: Vec::new(),
            text: Vec::new(),
        };
        let pieces = self.pieces(path)?;
        let is_list = pieces.len() > 1;
        for piece in pieces {
            if cancel.is_cancelled() {
                bail!(self.core.aborted.clone());
            }
            let split = self
                .classify(&piece)
                .with_context(|| format!("grep path `{piece}`"))?;
            match &split {
                Split::Address { .. } => {
                    let Some(addresses) = self.addresses.as_ref() else {
                        bail!("`{piece}` is an address, and this grep tool has no address sources");
                    };
                    let ctx = AddrCtx {
                        local_root: &addresses.local_root,
                        spill: &*self.core.spill,
                        sources: Some(&addresses.sources),
                        devices: Some(&addresses.devices),
                        docs: addresses.docs.as_deref(),
                    };
                    let origin = match addr::address_source(&split, &addresses.schemes, &ctx) {
                        Ok(origin) => origin,
                        // A listed address that fails resolution stays a missing entry so the other
                        // entries are searched. A single address keeps the scheme's own error.
                        Err(error) => {
                            if is_list {
                                roots.missing.push(piece);
                                continue;
                            }
                            return Err(error);
                        }
                    };
                    match origin {
                        Some(file) => {
                            crate::env::refuse(self.core.index.as_ref(), &file)?;
                            match std::fs::metadata(&file) {
                                Ok(metadata) => roots.found.push(Root {
                                    path: file,
                                    is_dir: metadata.is_dir(),
                                    display: piece,
                                    address: true,
                                }),
                                Err(_) => roots.missing.push(piece),
                            }
                        }
                        None => match addr::address_read(&split, &addresses.schemes, &ctx).await {
                            Ok(content) => roots.text.push(TextRoot {
                                display: piece,
                                content,
                            }),
                            Err(error) => {
                                if is_list {
                                    roots.missing.push(piece);
                                } else {
                                    return Err(error);
                                }
                            }
                        },
                    }
                }
                Split::File { .. } => {
                    let root = resolve_to_cwd(&piece, &self.core.cwd)?;
                    match std::fs::metadata(&root) {
                        Ok(metadata) => roots.found.push(Root {
                            path: root,
                            is_dir: metadata.is_dir(),
                            display: String::new(),
                            address: false,
                        }),
                        Err(_) => roots.missing.push(display_path(&self.core.cwd, &root)),
                    }
                }
            }
        }
        if roots.found.is_empty() && roots.text.is_empty() {
            bail!(
                "Path not found: {}; list each target in the semicolon-delimited `path`, as in `crates/a;crates/b`",
                roots.missing.join(", ")
            );
        }
        Ok(roots)
    }
}

impl GrepTool {
    /// A search that names only regular files starts at once. Any other one walks, so it first
    /// takes a walk slot, and its result records the wait for one. The roots are resolved once here,
    /// on the async side, because an address is read through its scheme, which awaits.
    async fn search_async(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let roots = self.resolve_roots(path, cancel).await?;
        let files_only = args.contains_key("path")
            && roots.missing.is_empty()
            && roots.text.is_empty()
            && !roots.found.is_empty()
            && roots.found.iter().all(|root| !root.is_dir);
        if files_only {
            return self
                .on_blocking(args, cancel, move |core, args, cancel| {
                    core.search(args, &roots, cancel, Vec::new())
                })
                .await;
        }
        let Some(slot) = self.core.walk_limit.acquire(cancel).await else {
            bail!(self.core.aborted.clone())
        };
        let helpers = self.core.walk_limit.helper_permits();
        let permit = slot.permit;
        let mut result = self
            .on_blocking(args, cancel, move |core, args, cancel| {
                // Held by the thread: a cancelled call leaves the slot taken until the search ends.
                let _permit = permit;
                core.search(args, &roots, cancel, helpers)
            })
            .await?;
        record_wait(&mut result, slot.waited);
        Ok(result)
    }

    /// Runs `work` on a blocking thread: it reads the file system, and on the daemon's one
    /// runtime thread it would stall every session. The thread gets a copy of the search core, which
    /// holds no `Rc`, and stops itself on the same token. A result that is already in hand wins over
    /// a cancel that arrives in the same poll.
    async fn on_blocking<T: Send + 'static>(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
        work: impl FnOnce(&GrepCore, &JsonObject, &CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let core = self.core.clone();
        let args = args.clone();
        let worker_cancel = cancel.clone();
        let handle = tokio::task::spawn_blocking(move || work(&core, &args, &worker_cancel));
        tokio::pin!(handle);
        tokio::select! {
            biased;
            joined = &mut handle => {
                Ok(joined.map_err(|error| anyhow!("grep search failed: {error}"))??)
            }
            () = cancel.cancelled() => {
                if let Some(joined) = futures_util::future::FutureExt::now_or_never(&mut handle) {
                    return joined.map_err(|error| anyhow!("grep search failed: {error}"))?;
                }
                bail!(self.core.aborted.clone())
            }
        }
    }
}

impl AgentTool for GrepTool {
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
            // A search past `bash.asyncThresholdSecs` moves to a job, as a bash command does, so a
            // slow tree never holds the agent's turn. The job outlives this call: its result reaches
            // the model as a message when it settles.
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
                        move |job| Box::pin(async move { tool.search_async(&args, &job).await }),
                    )
                    .await;
            }
            self.search_async(args, cancel).await
        })
    }
}

fn definition(limits: ToolLimits) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Search file contents: matching lines with paths and line numbers. Truncated to {} matches (default `limit`) or {}; lines cut at {} characters.",
            limits.grep_limit,
            format_size(limits.max_bytes),
            limits.grep_max_line_length,
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regex unless `literal`",
                },
                "path": {
                    "type": "string",
                    "description": "File, directory or address as `read` takes them (`agent://<id>`, `skill://<name>`, `fr://<name>`, and the others); several: `;`. See `docs://docs/tools.md#grep`.",
                },
                "glob": {
                    "type": "string",
                },
                "ignoreCase": {
                    "type": "boolean",
                },
                "literal": {
                    "type": "boolean",
                },
                "mode": {
                    "type": "string",
                    "enum": ["content", "count", "filesWithMatches"],
                    "description": "Default content. count: matching lines per file and total; reads every file, ignores limit and skip. filesWithMatches: paths only",
                },
                "context": {
                    "type": "number",
                    "description": format!(
                        "Lines around each match (default {}, max {})",
                        limits.grep_default_context, limits.grep_max_context
                    ),
                },
                "limit": {
                    "type": "number",
                },
                "skip": {
                    "type": "integer",
                    "minimum": 0,
                },
                "gitignore": {
                    "type": "boolean",
                    "description": GITIGNORE_DESCRIPTION,
                },
            },
            "required": ["pattern"],
        }),
    }
}

/// The paths one call listed, each resolved once.
struct Roots {
    /// The roots on disk, in the order the call listed them.
    found: Vec<Root>,
    /// What the listed paths name that is not searched: an address as written, or a file's
    /// cwd-relative name, for a path that does not exist.
    missing: Vec<String>,
    /// The text of the addresses that name no file, searched in memory.
    text: Vec<TextRoot>,
}

/// A root on disk: a file or a directory.
struct Root {
    path: PathBuf,
    is_dir: bool,
    /// The address as the call wrote it, for an address root.
    display: String,
    /// Whether the root is an address, whose results show `display` in place of its path.
    address: bool,
}

/// The text an address read, searched in memory. Its results show the address.
struct TextRoot {
    display: String,
    content: String,
}

struct Match {
    path: PathBuf,
    /// The address of the source that produced this match, when it came from an address.
    display: Option<String>,
    line: Line,
    /// The lines shown around the match, in file order, including the match line. Empty when
    /// the context is 0.
    window: Vec<Line>,
}

/// What one call may still read from files.
struct ReadBudget {
    left: usize,
    /// Set once the search stopped short: a file had more to read with nothing left, or the
    /// deadline passed.
    cut: bool,
    /// The files searched, whole or in part.
    files: usize,
    deadline: Deadline,
    /// The deadline is what set `cut`.
    expired: bool,
}

impl ReadBudget {
    /// Whether the deadline has passed; if so the search is cut.
    fn expire(&mut self) -> bool {
        let passed = self.deadline.passed();
        if passed && !self.cut {
            self.cut = true;
            self.expired = true;
        }
        passed
    }
}

/// A file read within the call's [`ReadBudget`]. Bytes are counted as read, so a binary file costs
/// what the searcher read before it quit. At the limit the read fails rather than ending the file,
/// so the searcher never matches a line cut short.
struct Budgeted<'a, R> {
    reader: R,
    budget: &'a mut ReadBudget,
}

impl<R: Read> Read for Budgeted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !buf.is_empty() && self.budget.expire() {
            return Err(deadline_error());
        }
        if self.budget.left == 0 && !buf.is_empty() {
            // A source that ends exactly at the limit is whole.
            if self.reader.read(&mut [0])? == 0 {
                return Ok(0);
            }
            self.budget.cut = true;
            return Err(io::Error::other("grep read limit reached"));
        }
        let len = buf.len().min(self.budget.left);
        let read = self.reader.read(&mut buf[..len])?;
        self.budget.left -= read;
        Ok(read)
    }
}

/// A searcher with `context` lines around each match, the given binary handling and heap limit.
fn build_searcher(context: usize, binary: BinaryDetection, heap_limit: Option<usize>) -> Searcher {
    SearcherBuilder::new()
        .binary_detection(binary)
        .before_context(context)
        .after_context(context)
        .heap_limit(heap_limit)
        .build()
}

/// What one call gathers as it searches its sources: the page of matches, each source's matching-line
/// count, the paths it could not read and the read budget, with the searchers the sources share.
struct Scan<'a> {
    matcher: &'a RegexMatcher,
    mode: Mode,
    context: usize,
    max_line: usize,
    heap_limit: usize,
    /// Shared by the files a walk finds, which must not grow: see [`SEARCHER_BUFFER_BYTES`].
    walked: Searcher,
    /// For a file a root names, and for text: a binary there is converted, not quit at.
    named: Searcher,
    cancel: &'a CancellationToken,
    aborted: &'a str,
    page: Page,
    hits: Vec<(String, u64)>,
    /// Each with the path it is about, when the walk names one.
    errors: Vec<(Option<PathBuf>, String)>,
    budget: ReadBudget,
}

impl Scan<'_> {
    /// Searches one walked file from the bytes a helper read ahead, or reads it itself when it did not
    /// (see [`Prefetched::reader`]). `named` when a root names it: a file handed over by name converts
    /// a binary rather than quitting, as a walk does not.
    fn file_prefetched(
        &mut self,
        path: &Path,
        named: bool,
        display: String,
        prefetched: &Prefetched,
    ) -> Result<()> {
        self.source(path, named, Some(display), || prefetched.reader(path))
    }

    /// Searches the text an address read, under the address its results show.
    fn text(&mut self, text: &TextRoot) -> Result<()> {
        self.source(Path::new(&text.display), true, Some(text.display.clone()), || {
            Ok(io::Cursor::new(text.content.as_bytes()))
        })
    }

    /// Searches the bytes `open` gives, read through the budget. `display` is the address a match
    /// shows when the source is an address, `None` for a plain file. A searcher over its buffer is
    /// run again as [`within_heap_limit`] describes.
    fn source<R: Read>(
        &mut self,
        path: &Path,
        named: bool,
        display: Option<String>,
        open: impl Fn() -> io::Result<R>,
    ) -> Result<()> {
        let context = self.context;
        let max_line = self.max_line;
        let mode = self.mode;
        let heap_limit = self.heap_limit;
        let matcher = self.matcher;
        let cancel = self.cancel;
        let aborted = self.aborted;
        let binary = if named {
            BinaryDetection::convert(0)
        } else {
            BinaryDetection::quit(0)
        };
        let with_heap_limit = |bytes| build_searcher(context, binary.clone(), bytes);
        let searcher = if named {
            &mut self.named
        } else {
            &mut self.walked
        };
        let page = &mut self.page;
        let hits = &mut self.hits;
        let errors = &mut self.errors;
        let budget = &mut self.budget;
        // A repeat over the heap limit starts from here, so a source is charged once.
        let left = budget.left;
        let deadline = budget.deadline;
        match mode {
            Mode::Content => {
                let first_kept = page.kept.len();
                let to_skip = page.to_skip;
                let searched = within_heap_limit(
                    searcher,
                    with_heap_limit,
                    heap_limit,
                    cancel,
                    deadline,
                    |searcher| {
                        page.kept.truncate(first_kept);
                        page.to_skip = to_skip;
                        let mut around = Around {
                            page: &mut *page,
                            path,
                            display: display.clone(),
                            context,
                            max_line,
                            ring: VecDeque::new(),
                            store: BTreeMap::new(),
                            last_kept: None,
                        };
                        budget.left = left;
                        let searched = open().and_then(|reader| {
                            let reader = Budgeted {
                                reader,
                                budget: &mut *budget,
                            };
                            searcher.search_reader(matcher, reader, &mut around)
                        });
                        around.fill_windows(first_kept);
                        searched
                    },
                );
                let Some(searched) = searched else {
                    bail!(aborted.to_owned());
                };
                if searched.is_ok() || budget.left < left {
                    budget.files += 1;
                }
                // A source the deadline ended is cut, not unreadable.
                if searched.is_err() {
                    budget.expire();
                }
                // The read limit ends a source with an error; what it matched stands.
                if let Err(error) = searched
                    && !budget.cut
                {
                    errors.push((
                        Some(path.to_path_buf()),
                        format!("{}: {error}", path.display()),
                    ));
                }
            }
            Mode::Count | Mode::FilesWithMatches => {
                let mut count = 0;
                let searched = within_heap_limit(
                    searcher,
                    with_heap_limit,
                    heap_limit,
                    cancel,
                    deadline,
                    |searcher| {
                        let mut tally = Tally {
                            count: 0,
                            first_only: mode == Mode::FilesWithMatches,
                        };
                        budget.left = left;
                        let searched = open().and_then(|reader| {
                            let reader = Budgeted {
                                reader,
                                budget: &mut *budget,
                            };
                            searcher.search_reader(matcher, reader, &mut tally)
                        });
                        count = tally.count;
                        searched
                    },
                );
                let Some(searched) = searched else {
                    bail!(aborted.to_owned());
                };
                if searched.is_ok() || budget.left < left {
                    budget.files += 1;
                }
                if searched.is_err() {
                    budget.expire();
                }
                match searched {
                    Err(error) if !budget.cut => {
                        errors.push((
                            Some(path.to_path_buf()),
                            format!("{}: {error}", path.display()),
                        ));
                    }
                    _ => {
                        if count > 0 {
                            hits.push((
                                display.clone().unwrap_or_else(|| path.display().to_string()),
                                count,
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// A read-ahead helper as the search holds it: the batches sent to it, the answers it gives and the
/// buffers the search hands back to it.
type Helper = (
    Sender<Vec<PathBuf>>,
    Receiver<Vec<Prefetched>>,
    Sender<Vec<u8>>,
);

/// A walk entry the search has pulled but not yet consumed, in walk order.
enum Walked {
    /// A file, with the chunk its helper answers in and its slot there.
    File {
        chunk: usize,
        slot: usize,
        path: PathBuf,
        named: bool,
        display: String,
    },
    /// An entry that is not a file: nothing to search.
    Other,
    /// A walk error, recorded when the search reaches it.
    Error(ignore::Error),
}

/// What a helper read of a walked file: the bytes up to `PREFETCH_MAX_BYTES`, or why it could not be
/// read. The search replays it in place of reading the file itself.
enum Prefetched {
    /// The whole file.
    Whole(Vec<u8>),
    /// A file over `PREFETCH_MAX_BYTES`, which the search reads itself through its budget.
    Skip,
    /// The file could not be opened.
    Failed {
        kind: io::ErrorKind,
        message: String,
    },
    /// The bytes read before a read error, which ends the file.
    Partial {
        bytes: Vec<u8>,
        kind: io::ErrorKind,
        message: String,
    },
}

impl Prefetched {
    /// The reader the search takes the file from, for each time it is searched: the bytes replayed
    /// from the start, then the error the read ended with; or the file itself, read as the search
    /// always read it.
    fn reader<'a>(&'a self, path: &Path) -> io::Result<PrefetchedReader<'a>> {
        match self {
            Self::Whole(bytes) => Ok(PrefetchedReader::Bytes {
                data: bytes.as_slice(),
                pos: 0,
                error: None,
            }),
            Self::Partial {
                bytes,
                kind,
                message,
            } => Ok(PrefetchedReader::Bytes {
                data: bytes.as_slice(),
                pos: 0,
                error: Some((*kind, message.clone())),
            }),
            Self::Skip => Ok(PrefetchedReader::File(File::open(path)?)),
            Self::Failed { kind, message } => Err(io::Error::new(*kind, message.clone())),
        }
    }

    /// The buffer the read left its bytes in, which the search hands back to a helper to reuse.
    fn into_buffer(self) -> Option<Vec<u8>> {
        match self {
            Self::Whole(bytes) | Self::Partial { bytes, .. } => Some(bytes),
            Self::Skip | Self::Failed { .. } => None,
        }
    }
}

/// The reader a search takes a walked file from: the bytes a helper read ahead, then the error that
/// read ended with, or the file itself.
enum PrefetchedReader<'a> {
    Bytes {
        data: &'a [u8],
        pos: usize,
        error: Option<(io::ErrorKind, String)>,
    },
    File(File),
}

impl Read for PrefetchedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.read(buf),
            Self::Bytes { data, pos, error } => {
                let rest = &data[*pos..];
                if rest.is_empty() {
                    return match error.take() {
                        Some((kind, message)) => Err(io::Error::new(kind, message)),
                        None => Ok(0),
                    };
                }
                let len = rest.len().min(buf.len());
                buf[..len].copy_from_slice(&rest[..len]);
                *pos += len;
                Ok(len)
            }
        }
    }
}

/// Reads `path` up to `PREFETCH_MAX_BYTES` into `buf` (cleared first). Returns the outcome and,
/// when the buffer was not taken into it, the buffer to reuse.
fn prefetch_into(path: &Path, mut buf: Vec<u8>) -> (Prefetched, Option<Vec<u8>>) {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            let failed = Prefetched::Failed {
                kind: error.kind(),
                message: error.to_string(),
            };
            return (failed, Some(buf));
        }
    };
    // A file over the limit is skipped by its size, so none of its bytes are read here.
    if file
        .metadata()
        .is_ok_and(|meta| meta.len() > PREFETCH_MAX_BYTES as u64)
    {
        return (Prefetched::Skip, Some(buf));
    }
    buf.clear();
    // One byte past the limit tells a file over it from one that fits.
    let read = file
        .take(PREFETCH_MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf);
    if buf.len() > PREFETCH_MAX_BYTES {
        // A buffer grown past four limits is freed, not kept for reuse.
        let keep = if buf.capacity() > 4 * PREFETCH_MAX_BYTES {
            Vec::new()
        } else {
            buf
        };
        return (Prefetched::Skip, Some(keep));
    }
    match read {
        Ok(_) => (Prefetched::Whole(buf), None),
        Err(error) => (
            Prefetched::Partial {
                bytes: buf,
                kind: error.kind(),
                message: error.to_string(),
            },
            None,
        ),
    }
}

/// Reads the batches sent to it, in the order sent, and answers each with one outcome per file.
/// `_permit` is the helper's walk slot, held until the helper ends. `recycle` returns the buffers
/// the search is done with. Once `stop` is set, a batch still queued is skipped unread.
fn prefetch_worker(
    _permit: tokio::sync::OwnedSemaphorePermit,
    jobs: Receiver<Vec<PathBuf>>,
    results: Sender<Vec<Prefetched>>,
    recycle: Receiver<Vec<u8>>,
    stop: &AtomicBool,
) {
    let mut spare: Vec<Vec<u8>> = Vec::new();
    for batch in jobs {
        spare.extend(recycle.try_iter());
        if stop.load(Ordering::Relaxed) {
            continue;
        }
        let mut out = Vec::with_capacity(batch.len());
        let mut stopped = false;
        for path in &batch {
            if stop.load(Ordering::Relaxed) {
                stopped = true;
                break;
            }
            let (prefetched, unused) = prefetch_into(path, spare.pop().unwrap_or_default());
            out.push(prefetched);
            if let Some(buf) = unused {
                spare.push(buf);
            }
        }
        if !stopped && results.send(out).is_err() {
            break;
        }
    }
}

/// Sends the open chunk, `open`, as one job to the helper that reads chunk `next`, then moves on to
/// the next chunk.
fn send_chunk(readers: &[Helper], next: &mut usize, open: &mut Vec<PathBuf>) {
    let (jobs, _, _) = &readers[*next % readers.len()];
    jobs.send(std::mem::take(open))
        .expect("a read-ahead helper runs until the walk ends");
    *next += 1;
}

/// The error that ends a file the walk deadline cut.
fn deadline_error() -> io::Error {
    io::Error::other("grep walk deadline reached")
}

/// Runs `attempt` with `shared`, which is limited to [`SEARCHER_BUFFER_BYTES`] or a smaller
/// `heap_limit`. While a line of the file is over the last limit, runs it again with a new searcher:
/// first one limited to `heap_limit`, then one with no limit under [`OVERSIZE`]. `attempt` first
/// drops what its last run gave the sink, so there is no repeat past `deadline`, which fails instead
/// and keeps it. `None` when cancelled before a repeat. Blocks, so it needs a blocking thread.
fn within_heap_limit(
    shared: &mut Searcher,
    with_heap_limit: impl Fn(Option<usize>) -> Searcher,
    heap_limit: usize,
    cancel: &CancellationToken,
    deadline: Deadline,
    mut attempt: impl FnMut(&mut Searcher) -> io::Result<()>,
) -> Option<io::Result<()>> {
    match attempt(shared) {
        Err(error) if over_heap_limit(&error, heap_limit.min(SEARCHER_BUFFER_BYTES)) => {}
        searched => return Some(searched),
    }
    if heap_limit > SEARCHER_BUFFER_BYTES {
        if cancel.is_cancelled() {
            return None;
        }
        if deadline.passed() {
            return Some(Err(deadline_error()));
        }
        // Each new searcher is a temporary: its buffer is freed at the end of its statement.
        let searched = attempt(&mut with_heap_limit(Some(heap_limit)));
        match searched {
            Err(error) if over_heap_limit(&error, heap_limit) => {}
            searched => return Some(searched),
        }
    }
    let locked = tokio::runtime::Handle::current()
        .block_on(cancel.run_until_cancelled(deadline.bound(OVERSIZE.lock())))?;
    let Some(guard) = locked.filter(|_| !deadline.passed()) else {
        return Some(Err(deadline_error()));
    };
    // This buffer is freed before the lock is.
    let searched = attempt(&mut with_heap_limit(None));
    drop(guard);
    Some(searched)
}

/// Whether `error` is grep-searcher's refusal to grow a buffer past `heap_limit`. It has no type of
/// its own, so its kind and message identify it.
fn over_heap_limit(error: &io::Error, heap_limit: usize) -> bool {
    error.kind() == io::ErrorKind::Other
        && error.to_string() == format!("configured allocation limit ({heap_limit}) exceeded")
}

/// The output of a search: the matching lines, each file's matching-line count, or the paths of the files with a match.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Content,
    Count,
    FilesWithMatches,
}

impl Mode {
    /// The `mode` argument; absent is `content`. Any other value is an error, as `skip` is.
    fn from_args(args: &JsonObject) -> Result<Self> {
        match args.get("mode") {
            None => Ok(Self::Content),
            Some(value) => match value.as_str() {
                Some("content") => Ok(Self::Content),
                Some("count") => Ok(Self::Count),
                Some("filesWithMatches") => Ok(Self::FilesWithMatches),
                _ => bail!("mode must be content, count or filesWithMatches, got {value}"),
            },
        }
    }
}

struct Page {
    to_skip: usize,
    limit: usize,
    kept: Vec<Match>,
}

impl Page {
    fn new(skip: usize, limit: usize) -> Self {
        Self {
            to_skip: skip,
            limit,
            kept: Vec::new(),
        }
    }

    fn offer(&mut self, build: impl FnOnce() -> Match) -> bool {
        if self.to_skip > 0 {
            self.to_skip -= 1;
        } else {
            self.kept.push(build());
        }
        !self.is_full()
    }

    fn is_full(&self) -> bool {
        self.kept.len() >= self.limit
    }
}

/// A line the search delivered, cut once at capture so a very long line costs bounded memory.
#[derive(Clone)]
struct Line {
    number: u64,
    text: String,
    cut: bool,
}

impl Line {
    fn new(number: u64, raw: &str, max_line: usize) -> Self {
        let cut = truncate_line(&sanitize(raw), max_line);
        Self {
            number,
            text: cut.text,
            cut: cut.was_truncated,
        }
    }
}

/// The sink of a `count` or `filesWithMatches` search: counts a file's matching lines. `filesWithMatches` stops the file at its first match, one is enough.
struct Tally {
    count: u64,
    first_only: bool,
}

impl Sink for Tally {
    type Error = io::Error;
    fn matched(&mut self, _: &Searcher, _: &SinkMatch<'_>) -> Result<bool, io::Error> {
        self.count += 1;
        Ok(!self.first_only)
    }
}

/// The sink of one file's search. Matches go to `page`. With context, `ring` holds the last
/// `context` lines delivered, `store` the lines a kept match's window needs, and `last_kept` the
/// line of the latest kept match.
struct Around<'a> {
    page: &'a mut Page,
    path: &'a Path,
    display: Option<String>,
    context: usize,
    max_line: usize,
    ring: VecDeque<Line>,
    store: BTreeMap<u64, Line>,
    last_kept: Option<u64>,
}

impl Around<'_> {
    /// Takes one line the searcher delivered, as a match or as context. Returns whether the search
    /// goes on.
    fn line(&mut self, number: u64, raw: &str, is_match: bool) -> bool {
        if self.context == 0 {
            return self.page.offer(|| Match {
                path: self.path.to_path_buf(),
                display: self.display.clone(),
                line: Line::new(number, raw, self.max_line),
                window: Vec::new(),
            });
        }
        let reach = u64::try_from(self.context).unwrap_or(u64::MAX);
        let line = Line::new(number, raw, self.max_line);
        if self
            .last_kept
            .is_some_and(|last| number <= last.saturating_add(reach))
        {
            self.store.insert(number, line.clone());
        }
        if is_match && !self.page.is_full() {
            let kept_before = self.page.kept.len();
            self.page.offer(|| Match {
                path: self.path.to_path_buf(),
                display: self.display.clone(),
                line: line.clone(),
                window: Vec::new(),
            });
            if self.page.kept.len() > kept_before {
                let first = number.saturating_sub(reach);
                for before in self.ring.iter().filter(|before| before.number >= first) {
                    self.store
                        .entry(before.number)
                        .or_insert_with(|| before.clone());
                }
                self.store.insert(number, line.clone());
                self.last_kept = Some(number);
            }
        }
        self.ring.push_back(line);
        while self.ring.len() > self.context {
            self.ring.pop_front();
        }
        match self.last_kept {
            Some(last) if self.page.is_full() => number < last.saturating_add(reach),
            _ => true,
        }
    }

    /// Gives each match kept since `first` the lines its window shows, from the store.
    fn fill_windows(&mut self, first: usize) {
        let reach = u64::try_from(self.context).unwrap_or(u64::MAX);
        for found in &mut self.page.kept[first..] {
            let from = found.line.number.saturating_sub(reach);
            let to = found.line.number.saturating_add(reach);
            found.window = self
                .store
                .range(from..=to)
                .map(|(_, line)| line.clone())
                .collect();
        }
    }
}

impl Sink for Around<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        let number = mat
            .line_number()
            .ok_or_else(|| io::Error::other("line numbers are not enabled"))?;
        Ok(self.line(number, &String::from_utf8_lossy(mat.bytes()), true))
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, io::Error> {
        let number = context
            .line_number()
            .ok_or_else(|| io::Error::other("line numbers are not enabled"))?;
        Ok(self.line(number, &String::from_utf8_lossy(context.bytes()), false))
    }
}

/// Pi's sanitize before display: CRs removed, one trailing newline dropped.
fn sanitize(line: &str) -> String {
    let mut text = line.replace('\r', "");
    if text.ends_with('\n') {
        text.pop();
    }
    text
}

/// The path a walk error is about.
fn error_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        ignore::Error::Loop { child, .. } => Some(child),
        _ => None,
    }
}

/// Pi's `formatPath`: relative to the search root for a directory search, the basename for a
/// file search, with posix separators.
fn format_path(search_path: &Path, absolute: &Path, search_is_dir: bool) -> String {
    if search_is_dir && let Ok(relative) = absolute.strip_prefix(search_path) {
        return posix_components(relative);
    }
    absolute
        .file_name()
        .unwrap_or(absolute.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn display_path(cwd: &Path, absolute: &Path) -> String {
    match absolute.strip_prefix(cwd) {
        Ok(relative) => posix_components(relative),
        Err(_) => absolute.to_string_lossy().into_owned(),
    }
}

fn posix_components(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
/// The byte length of `lines` joined with `\n`, the length the output is cut to `maxBytes` by.
fn joined_len(lines: &[String]) -> usize {
    lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1)
}

/// Pi's `formatBlock`: the window of a match, `:` on the match line and `-` on context, each
/// line already cut at capture. Stops after the line that passes `budget` bytes of joined output.
/// Returns whether any printed line was cut.
fn format_block(
    window: &[Line],
    line_number: u64,
    relative: &str,
    budget: usize,
    out: &mut Vec<String>,
) -> bool {
    let mut truncated = false;
    let mut left = budget;
    for line in window {
        truncated |= line.cut;
        let text = if line.number == line_number {
            format!("{relative}:{}: {}", line.number, line.text)
        } else {
            format!("{relative}-{}- {}", line.number, line.text)
        };
        let cost = text.len() + usize::from(!out.is_empty());
        out.push(text);
        if cost > left {
            break;
        }
        left -= cost;
    }
    truncated
}
