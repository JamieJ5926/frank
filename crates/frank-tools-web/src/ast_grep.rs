use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use ignore::WalkBuilder;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use frank_ast::ast::language::{Language, LanguageTable};
use frank_ast::ast::ops::{Search, SourceError};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::truncate_line;
use frank_fs::path_utils::resolve_to_cwd;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::output::Notices;
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_api::spill::{Spill, SpillConfig};
use frank_tools::find::GitIgnore;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("ast_grep");

/// How many of the files that were not searched the notice names; the count covers all of them.
const NOT_SEARCHED_NAMED: usize = 5;

pub fn entry<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let languages: &LanguageTable = env.config.as_ref();
    let spill_config: &SpillConfig = env.config.as_ref();
    let refuser = env
        .host
        .handles
        .get::<Arc<dyn PathRefusal + Send + Sync>>()
        .map(|refuser| Arc::clone(&*refuser));
    Ok(Some(ToolDefinition {
        tool: Box::new(AstGrepTool::new(
            env.cwd,
            env.limits,
            languages,
            spill_config,
            env.scratch_dir,
            env.text.common.aborted.clone(),
            refuser,
        )?),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub(crate) const PROMPT_SNIPPET: &str =
    "Search code by syntax tree with ast-grep patterns (respects .gitignore)";

pub(crate) struct AstGrepTool {
    definition: Tool,
    /// Shared with the blocking thread each search runs on: the daemon answers every client from
    /// one thread, so a search that reads the disk never runs there.
    search: Arc<AstGrepSearch>,
}

struct AstGrepSearch {
    cwd: PathBuf,
    limits: ToolLimits,
    spill: Spill,
    languages: LanguageTable,
    aborted: String,
    /// The path refuser the session index mounts; its database and sidecars are kept out of the walk.
    /// `None` for a host that mounts no index.
    refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
}

struct Hit {
    path: String,
    line: usize,
    column: usize,
    text: String,
}

struct Source {
    file: PathBuf,
    path: String,
    language: Language,
}

impl AstGrepTool {
    pub(crate) fn new(
        cwd: &Path,
        limits: ToolLimits,
        languages: &LanguageTable,
        spill_config: &SpillConfig,
        scratch_dir: &Path,
        aborted: String,
        refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
    ) -> Result<Self> {
        Ok(Self {
            definition: definition(limits),
            search: Arc::new(AstGrepSearch {
                cwd: cwd.to_path_buf(),
                spill: Spill::new(&limits, spill_config, scratch_dir),
                limits,
                languages: languages.clone(),
                aborted,
                refuser,
            }),
        })
    }
}

impl AstGrepSearch {
    fn run(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        let pattern = args
            .get("pattern")
            .and_then(Value::as_str)
            .context("`pattern` must be a string")?;
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .context("`path` must be a string")?;
        let explicit = args
            .get("lang")
            .and_then(Value::as_str)
            .map(|name| {
                self.languages
                    .resolve(name)
                    .map_err(|error| anyhow!("{error}"))
            })
            .transpose()?;
        let mut search = Search::new(pattern)?;

        let root = resolve_to_cwd(path, &self.cwd)?;
        let Ok(root_metadata) = std::fs::metadata(&root) else {
            bail!("Path not found: {}", root.display());
        };
        // A named file that cannot be searched is the error; in a directory it is a notice.
        let named_file = root_metadata.is_file();
        if let Some(refuser) = &self.refuser {
            refuser.refuse(&root)?;
        }
        if let Some(language) = explicit {
            search
                .compile(language)
                .map_err(|error| anyhow::Error::msg(source_message(error)))?;
        }

        let mut walk = WalkBuilder::new(&root);
        walk.hidden(false)
            .add_custom_ignore_filename(".rgignore")
            .sort_by_file_name(|a, b| a.cmp(b));
        GitIgnore::from_args(args).apply(&mut walk, &root);
        let refused = frank_tools::env::walk_holds(self.refuser.as_ref());
        walk.filter_entry(move |entry| !refused(frank_tools::env::walk_entry(entry)));

        let mut walk_errors: Vec<String> = Vec::new();
        let mut sources: Vec<Source> = Vec::new();
        for entry in walk.build() {
            if cancel.is_cancelled() {
                bail!(self.aborted.clone());
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    walk_errors.push(error.to_string());
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let file = entry.path();
            let Some(language) =
                language_for_file(explicit, file, entry.depth() == 0, &self.languages)?
            else {
                continue;
            };
            sources.push(Source {
                file: file.to_path_buf(),
                path: display_path(&self.cwd, file),
                language,
            });
        }
        if !walk_errors.is_empty() {
            bail!("{}", walk_errors.join("\n"));
        }
        // Files read later sort after this display path, so an unread file never enters the kept prefix.
        sources.sort_by(|a, b| a.path.cmp(&b.path));

        let limit = self.limits.grep_limit;
        let mut hits: Vec<Hit> = Vec::new();
        let mut bad_patterns: Vec<Language> = Vec::new();
        let mut pattern_error: Option<String> = None;
        let mut pattern_failed = 0_usize;
        let mut not_searched: Vec<&str> = Vec::new();
        for source in &sources {
            if hits.len() > limit {
                break;
            }
            if bad_patterns.contains(&source.language) {
                pattern_failed += 1;
                continue;
            }
            frank_tools::env::refuse(self.refuser.as_ref(), &source.file)?;
            let text = match std::fs::read_to_string(&source.file) {
                Ok(text) => text,
                Err(error) if named_file => bail!("Cannot search {}: {error}", source.path),
                Err(_) => {
                    not_searched.push(&source.path);
                    continue;
                }
            };
            match search.search_source(&text, source.language) {
                Ok(matches) => {
                    for found in matches {
                        if hits.len() > limit {
                            break;
                        }
                        hits.push(Hit {
                            path: source.path.clone(),
                            line: found.line,
                            column: found.column,
                            text: found.text,
                        });
                    }
                }
                Err(SourceError::Syntax(message)) if named_file => bail!("{message}"),
                Err(SourceError::Syntax(_)) => not_searched.push(&source.path),
                Err(error @ SourceError::Pattern(_)) => {
                    bad_patterns.push(source.language);
                    pattern_failed += 1;
                    pattern_error.get_or_insert_with(|| source_message(error));
                }
            }
        }
        if let Some(message) = pattern_error
            && !sources.is_empty()
            && pattern_failed == sources.len()
        {
            bail!("{message}");
        }

        hits.sort_by(|a, b| (&a.path, a.line, a.column).cmp(&(&b.path, b.line, b.column)));
        let mut notices = Notices::default();
        if !not_searched.is_empty() {
            let count = not_searched.len();
            let mut names = not_searched[..count.min(NOT_SEARCHED_NAMED)].join(", ");
            if count > NOT_SEARCHED_NAMED {
                names.push_str(", ...");
            }
            notices.add(
                format!("{count} files not searched (syntax errors, unreadable or not UTF-8): {names}"),
                "filesNotSearched",
                json!(count),
            );
        }
        if hits.is_empty() {
            // Without a hit the reply would read as if these files had been searched.
            if pattern_failed > 0 {
                let languages: Vec<&str> = bad_patterns.iter().map(|language| language.name()).collect();
                notices.add(
                    format!(
                        "Pattern not valid for {pattern_failed} files ({})",
                        languages.join(", ")
                    ),
                    "patternNotCompiled",
                    json!(pattern_failed),
                );
            }
            return Ok(notices.into_result("No matches found".to_owned()));
        }

        if hits.len() > limit {
            hits.truncate(limit);
            notices.add(
                format!("{limit} matches limit reached. Refine pattern or path"),
                "matchLimitReached",
                json!(limit),
            );
        }
        let max_line = self.limits.grep_max_line_length;
        let mut lines_truncated = false;
        let mut output_lines: Vec<String> = Vec::with_capacity(hits.len());
        for hit in &hits {
            let cut = truncate_line(&hit.text, max_line);
            lines_truncated |= cut.was_truncated;
            output_lines.push(format!(
                "{}:{}:{} {}",
                hit.path, hit.line, hit.column, cut.text
            ));
        }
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
        Ok(notices.into_result(output))
    }
}

impl AgentTool for AstGrepTool {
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
        let search = Arc::clone(&self.search);
        let args = args.clone();
        let worker_cancel = cancel.clone();
        let aborted = search.aborted.clone();
        Box::pin(async move {
            // The blocking thread stops itself on the token. A result already in hand wins over a
            // cancel in the same poll, so a finished search is never thrown away.
            let handle = tokio::task::spawn_blocking(move || search.run(&args, &worker_cancel));
            tokio::pin!(handle);
            tokio::select! {
                biased;
                joined = &mut handle => {
                    joined.map_err(|error| anyhow!("ast_grep task failed: {error}"))?
                }
                () = cancel.cancelled() => {
                    if let Some(joined) = futures_util::future::FutureExt::now_or_never(&mut handle) {
                        return joined.map_err(|error| anyhow!("ast_grep task failed: {error}"))?;
                    }
                    bail!(aborted)
                }
            }
        })
    }
}

fn definition(limits: ToolLimits) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Search code by syntax tree. The pattern is code with $NAME for one node and $$$NAME for a run of nodes. Returns matches as path:line:column with the matched text. Output is capped at {} matches; long lines are cut to {} chars.",
            limits.grep_limit, limits.grep_max_line_length,
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Structural pattern, e.g. 'fn $NAME($$$ARGS) { $$$BODY }'",
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search",
                },
                "lang": {
                    "type": "string",
                    "description": "Language to parse as: an ast.languages key such as 'rs' or 'ts', or a grammar name such as 'python'. Default: each file's extension decides",
                },
            },
            "required": ["pattern", "path"],
            "additionalProperties": false,
        }),
    }
}

fn source_message(error: SourceError) -> String {
    match error {
        SourceError::Pattern(message) | SourceError::Syntax(message) => message,
    }
}

fn language_for_file(
    explicit: Option<Language>,
    path: &Path,
    is_root: bool,
    table: &LanguageTable,
) -> Result<Option<Language>> {
    match explicit {
        Some(language) if is_root => Ok(Some(language)),
        Some(language) => Ok((table.for_path(path) == Some(language)).then_some(language)),
        None => match table.for_path(path) {
            Some(language) => Ok(Some(language)),
            None if is_root => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy())
                    .unwrap_or_default();
                bail!("No language for {name}: pass lang, or add {ext} to ast.languages");
            }
            None => Ok(None),
        },
    }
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

