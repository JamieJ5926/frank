//! Structural code tools: `ast_rewrite`, `ast_block`, the `read` summary fold, and the
//! shared parse cache and kind tables they use.
//!
//! Source: donor repo crates/frank_ast/src/cache.rs at b134a9536, lines 24-88
//! (ParseCache), crates/frank_ast/src/summary.rs at b134a9536, lines 118-288
//! (summarize_code, collect_elidable_tree, kind tables). Rewrite and block queries live in
//! `rewrite.rs` and `block.rs`, each citing its donor lines.

mod block;
mod rewrite;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Context, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_tools::env::{Folded, Summarizer};
use frank_types::{JsonObject, Tool};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tree_sitter::{Node, Parser, Tree};

use frank_ast::ast::language::{Language, LanguageTable};
use frank_types::ToolName;

pub const REWRITE: ToolName = ToolName::new("ast_rewrite");
pub const BLOCK: ToolName = ToolName::new("ast_block");

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_api::spill::SpillConfig;

pub fn rewrite_entry<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: REWRITE,
        build: build_rewrite::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

pub fn block_entry<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: BLOCK,
        build: build_block::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

const AST_REWRITE_SNIPPET: &str =
    "Rewrite code by syntax tree, applying pattern and replacement rules";
const AST_BLOCK_SNIPPET: &str = "Find code block boundaries by syntax tree";

fn build_rewrite<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let languages: &LanguageTable = env.config.as_ref();
    let spill_config: &SpillConfig = env.config.as_ref();
    let sandbox = env.sandbox.clone();
    let refuser = env
        .host
        .handles
        .get::<Arc<dyn PathRefusal + Send + Sync>>()
        .map(|refuser| Arc::clone(&*refuser));
    Ok(Some(ToolDefinition {
        tool: Box::new(
            AstRewriteTool::new(
                env.cwd,
                env.limits,
                languages,
                spill_config,
                env.scratch_dir,
                env.text.common.aborted.clone(),
                Box::new(move |call_id: &str, rel: &str| {
                    sandbox.for_call(call_id).check_write(rel)
                }),
            )?
            .with_refuser(refuser),
        ),
        prompt_snippet: Some(AST_REWRITE_SNIPPET),
    }))
}

fn build_block<C: AsRef<LanguageTable> + AsRef<SpillConfig>, H>(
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
        tool: Box::new(
            AstBlockTool::new(
                env.cwd,
                env.limits,
                languages,
                spill_config,
                env.scratch_dir,
                env.text.common.aborted.clone(),
            )?
            .with_refuser(refuser),
        ),
        prompt_snippet: Some(AST_BLOCK_SNIPPET),
    }))
}
use frank_fmt::truncate::ToolLimits;
use frank_fs::durable_write::durable_write;
use frank_fs::path_utils::resolve_to_cwd;
use frank_tool_api::file_mutation_queue::{throw_if_cancelled, with_file_mutation_queue};
use frank_tool_api::output::Notices;
use frank_tool_api::spill::Spill;

static PARSE_CACHE: LazyLock<Mutex<ParseCache>> =
    LazyLock::new(|| Mutex::new(ParseCache::default()));

pub(crate) fn parse_cache() -> &'static Mutex<ParseCache> {
    LazyLock::force(&PARSE_CACHE)
}

/// One cached tree per language. An identical source reuses the tree; any other
/// source replaces the entry.
#[derive(Default)]
pub struct ParseCache {
    entries: RefCell<HashMap<Language, CachedParse>>,
    hits: Cell<u64>,
    parses: Cell<u64>,
}

struct CachedParse {
    source: String,
    tree: Tree,
}

impl ParseCache {
    pub(crate) fn get_or_parse(&self, source: &str, language: Language) -> Result<Tree> {
        let mut entries = self.entries.borrow_mut();
        if let Some(entry) = entries.get(&language)
            && entry.source == source
        {
            self.hits.set(self.hits.get() + 1);
            return Ok(entry.tree.clone());
        }
        let tree = parse_source(source, language)?;
        self.parses.set(self.parses.get() + 1);
        entries.insert(
            language,
            CachedParse {
                source: source.to_owned(),
                tree: tree.clone(),
            },
        );
        Ok(tree)
    }

    pub fn hits(&self) -> u64 {
        self.hits.get()
    }

    pub fn parses(&self) -> u64 {
        self.parses.get()
    }
}

fn parse_source(source: &str, language: Language) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&ast_grep_core::tree_sitter::LanguageExt::get_ts_language(
            &language,
        ))
        .map_err(|err| anyhow!("Failed to load tree-sitter language: {err}"))?;
    parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("failed to parse {} source", language.name()))
}

fn parse_tree(source: &str, language: Language) -> Result<Tree> {
    let cache = parse_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.get_or_parse(source, language)
}

/// Summarizes source for `read summary` with the run's configured languages.
pub struct CodeSummarizer {
    languages: LanguageTable,
}

impl CodeSummarizer {
    pub fn new(languages: &LanguageTable) -> Self {
        Self {
            languages: languages.clone(),
        }
    }
}

impl Summarizer for CodeSummarizer {
    fn summarize(
        &self,
        path: &Path,
        text: &str,
        min_body_lines: u32,
        min_comment_lines: u32,
    ) -> Option<Folded> {
        let language = self.languages.for_path(path)?;
        Some(summarize(text, language, min_body_lines, min_comment_lines))
    }
}

/// Floors: bodies fold at 2+ lines and comments at 4+, so short blocks stay readable.
fn summarize(
    source: &str,
    language: Language,
    min_body_lines: u32,
    min_comment_lines: u32,
) -> Folded {
    let source_lines: Vec<&str> = source.lines().collect();
    let verbatim = |cache_hits, cache_parses| Folded {
        language: language.name().to_owned(),
        elided: 0,
        lines: source_lines.iter().map(|line| (*line).to_owned()).collect(),
        cache_hits,
        cache_parses,
    };

    let tree = parse_tree(source, language)
        .ok()
        .filter(|tree| !tree.root_node().has_error());
    let (cache_hits, cache_parses) = {
        let cache = parse_cache().lock().unwrap_or_else(PoisonError::into_inner);
        (cache.hits(), cache.parses())
    };
    let Some(tree) = tree else {
        return verbatim(cache_hits, cache_parses);
    };
    let root = tree.root_node();

    let min_body = min_body_lines.max(2);
    let min_comment = min_comment_lines.max(4);
    let mut spans = Vec::new();
    collect_folds(root, language, min_body, min_comment, &mut spans);

    let mut hidden = vec![false; source_lines.len()];
    for span in spans {
        for line in span.start..=span.end {
            if let Some(slot) = hidden.get_mut(line as usize - 1) {
                *slot = true;
            }
        }
    }

    let mut lines = Vec::new();
    let mut elided = 0_usize;
    let mut run = 0_usize;
    for (text, is_hidden) in source_lines.iter().zip(&hidden) {
        if *is_hidden {
            run += 1;
            elided += 1;
            continue;
        }
        push_run(&mut lines, &mut run);
        lines.push((*text).to_owned());
    }
    push_run(&mut lines, &mut run);

    Folded {
        language: language.name().to_owned(),
        elided,
        lines,
        cache_hits,
        cache_parses,
    }
}

fn push_run(lines: &mut Vec<String>, run: &mut usize) {
    if *run > 0 {
        lines.push(format!("[{} lines elided]", *run));
        *run = 0;
    }
}

/// Inclusive 1-based line span hidden by a fold.
struct Span {
    start: u32,
    end: u32,
}

/// Only outermost folds are recorded. A comment inside an elided body is already hidden.
fn collect_folds(
    root: Node<'_>,
    language: Language,
    min_body: u32,
    min_comment: u32,
    out: &mut Vec<Span>,
) {
    let min_lines = min_body.min(min_comment);
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        let start = block::node_start_line(node);
        let end = block::node_content_end_line(node);
        let line_count = end.saturating_sub(start) + 1;
        if line_count < min_lines {
            continue;
        }

        if is_comment_kind(language, kind) {
            if line_count >= min_comment && start + 2 < end {
                out.push(Span {
                    start: start + 2,
                    end: end - 1,
                });
            }
            continue;
        }

        if is_elidable_kind(language, node) && line_count >= min_body {
            let span_start = start + 1;
            let span_end = end.saturating_sub(1);
            if span_start <= span_end {
                out.push(Span {
                    start: span_start,
                    end: span_end,
                });
                continue;
            }
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

fn is_comment_kind(language: Language, kind: &str) -> bool {
    match language {
        Language::TypeScript | Language::Tsx | Language::JavaScript => kind == "comment",
        Language::Rust => matches!(kind, "block_comment" | "line_comment"),
        Language::Python | Language::Bash | Language::Json | Language::Toml | Language::Yaml => {
            kind == "comment"
        }
    }
}

fn is_elidable_kind(language: Language, node: Node<'_>) -> bool {
    let kind = node.kind();
    match language {
        Language::TypeScript | Language::Tsx | Language::JavaScript => matches!(
            kind,
            "statement_block"
                | "function_body"
                | "object"
                | "array"
                | "template_string"
                | "interface_body"
                | "enum_body"
        ),
        Language::Rust => matches!(
            kind,
            "block"
                | "array_expression"
                | "tuple_expression"
                | "struct_expression"
                | "match_block"
                | "field_declaration_list"
                | "enum_variant_list"
        ),
        Language::Python => {
            let in_class = kind == "block"
                && node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "class_definition");
            matches!(
                kind,
                "block" | "dictionary" | "list" | "set" | "string" | "tuple" | "argument_list"
            ) && !in_class
        }
        Language::Bash => matches!(
            kind,
            "compound_statement" | "function_definition" | "array" | "heredoc_body"
        ),
        Language::Json => matches!(kind, "object" | "array"),
        // Eliding a TOML or YAML body deletes the only content worth reading.
        Language::Toml | Language::Yaml => false,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RewriteArgs {
    path: String,
    lang: Option<String>,
    rules: Vec<RewriteRule>,
    dry_run: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RewriteRule {
    pattern: String,
    replacement: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockArgs {
    path: String,
    line: Option<u32>,
    ranges: Option<String>,
}

/// Language from the explicit `lang` name, else from the file extension.
fn language_for(
    languages: &LanguageTable,
    absolute: &Path,
    lang: Option<&str>,
) -> Result<Language> {
    if let Some(name) = lang {
        return languages.resolve(name).map_err(|err| anyhow!("{err}"));
    }
    let ext = absolute
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("(none)");
    languages.for_path(absolute).ok_or_else(|| {
        anyhow!(
            "No language for {}: no ast.languages entry for .{ext}",
            absolute.display()
        )
    })
}

fn parse_ranges(spec: &str) -> Result<Vec<(u32, u32)>> {
    spec.split(',')
        .map(|part| -> Result<(u32, u32)> {
            let (start, end) = part.split_once('-').unwrap_or((part, part));
            match (start.trim().parse::<u32>(), end.trim().parse::<u32>()) {
                (Ok(start), Ok(end)) if start >= 1 && end >= start => Ok((start, end)),
                _ => bail!("Invalid ranges '{spec}': expected N-M[,N-M] with 1 <= N <= M"),
            }
        })
        .collect()
}

pub(crate) struct AstRewriteTool {
    cwd: PathBuf,
    limits: ToolLimits,
    languages: LanguageTable,
    spill: Spill,
    aborted: String,
    definition: Tool,
    /// Refuses a write outside the working directory, and every write when read-only.
    check_write: Box<CheckWrite>,
    /// The session index; a rewrite never reads or writes it. `None` for a host that mounts no index.
    refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
}

/// The write check a rewrite runs on each path it writes, captured from the run's sandbox. It takes
/// the call id, so a call an approval released from the box is checked with its own sandbox.
type CheckWrite = dyn Fn(&str, &str) -> Result<PathBuf> + Send + Sync;

impl AstRewriteTool {
    pub(crate) fn new(
        cwd: &Path,
        limits: ToolLimits,
        languages: &LanguageTable,
        spill_config: &SpillConfig,
        scratch_dir: &Path,
        aborted: String,
        check_write: Box<CheckWrite>,
    ) -> Result<Self> {
        Ok(Self {
            cwd: cwd.to_path_buf(),
            spill: Spill::new(&limits, spill_config, scratch_dir),
            limits,
            languages: languages.clone(),
            aborted,
            definition: rewrite_definition(),
            check_write,
            refuser: None,
        })
    }

    /// The path refuser the session index mounts; a rewrite refuses to name the index.
    pub(crate) fn with_refuser(
        mut self,
        refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
    ) -> Self {
        self.refuser = refuser;
        self
    }

    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let RewriteArgs {
            path,
            lang,
            rules,
            dry_run,
        } = RewriteArgs::deserialize(args)?;
        if rules.is_empty() {
            bail!("ast_rewrite needs at least one rule");
        }
        let absolute = resolve_to_cwd(&path, &self.cwd)?;
        // Their errors surface after the refusal, which runs beside the read.
        let language = language_for(&self.languages, &absolute, lang.as_deref());
        let pairs: Vec<(String, String)> = rules
            .into_iter()
            .map(|rule| (rule.pattern, rule.replacement))
            .collect();
        let dry_run = dry_run.unwrap_or(false);
        let writable = if dry_run {
            Ok(())
        } else {
            (self.check_write)(call_id, &path).map(drop)
        };

        let (rewritten, count) = with_file_mutation_queue(&absolute, async {
            throw_if_cancelled(cancel, &self.aborted)?;
            let refuser = self.refuser.clone();
            let file = absolute.clone();
            let (language, source) = blocking(cancel, &self.aborted, move || {
                if let Some(refuser) = &refuser {
                    refuser.refuse(&file)?;
                }
                let language = language?;
                writable?;
                let source = std::fs::read_to_string(&file)
                    .with_context(|| format!("cannot read {}", file.display()))?;
                Ok((language, source))
            })
            .await?;
            let (rewritten, count) = rewrite::rewrite_source(&source, language, &pairs)?;
            throw_if_cancelled(cancel, &self.aborted)?;
            if !dry_run && count > 0 {
                let target = absolute.clone();
                let text = rewritten.clone();
                let refuser = self.refuser.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(refuser) = &refuser {
                        refuser.refuse(&target)?;
                    }
                    anyhow::Ok(durable_write(&target, text.as_bytes()))
                })
                .await
                .with_context(|| format!("cannot write {}", absolute.display()))??
                .with_context(|| format!("cannot write {}", absolute.display()))?;
            }
            Ok((rewritten, count))
        })
        .await?;

        let header = if dry_run {
            format!("{count} edits applied (dry run, {path} unchanged)")
        } else {
            format!("{count} edits applied")
        };
        let output = if dry_run {
            format!("{header}\n{rewritten}")
        } else {
            header
        };
        let mut notices = Notices::default();
        let output = notices.truncate_bytes(&output, self.limits, &self.spill);
        Ok(notices.into_result(output))
    }
}

impl AgentTool for AstRewriteTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// A rewrite writes files unless dryRun is set.
    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        arguments.get("dryRun").and_then(serde_json::Value::as_bool) == Some(true)
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, cancel))
    }
}

fn rewrite_definition() -> Tool {
    Tool {
        name: "ast_rewrite".to_owned(),
        description: "Rewrite code by syntax tree. Each rule is a pattern (code with $NAME for one node and $$$NAME for a run of nodes) and a replacement that reuses the bound names. Rules apply in order to the file. A file with syntax errors is refused. Set dryRun to preview the result without writing.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File to rewrite." },
                "lang": { "type": "string", "description": "Grammar name from ast.languages. Defaults to the file extension." },
                "rules": {
                    "description": "Rewrite rules, applied in order. Each pattern is code with $NAME for one node and $$$NAME for a run of nodes; the replacement reuses those names.",
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "replacement": { "type": "string" }
                        },
                        "required": ["pattern", "replacement"],
                        "additionalProperties": false
                    }
                },
                "dryRun": { "type": "boolean", "description": "Preview the rewritten file without writing it." }
            },
            "required": ["path", "rules"],
            "additionalProperties": false
        }),
    }
}

pub(crate) struct AstBlockTool {
    cwd: PathBuf,
    limits: ToolLimits,
    languages: LanguageTable,
    spill: Spill,
    aborted: String,
    definition: Tool,
    /// The session index; a block read never opens it. `None` for a host that mounts no index.
    refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
}

impl AstBlockTool {
    pub(crate) fn new(
        cwd: &Path,
        limits: ToolLimits,
        languages: &LanguageTable,
        spill_config: &SpillConfig,
        scratch_dir: &Path,
        aborted: String,
    ) -> Result<Self> {
        Ok(Self {
            cwd: cwd.to_path_buf(),
            spill: Spill::new(&limits, spill_config, scratch_dir),
            limits,
            languages: languages.clone(),
            aborted,
            definition: block_definition(),
            refuser: None,
        })
    }

    /// The path refuser the session index mounts; a block read refuses to open the index.
    pub(crate) fn with_refuser(
        mut self,
        refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
    ) -> Self {
        self.refuser = refuser;
        self
    }

    async fn blocks(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let BlockArgs { path, line, ranges } = BlockArgs::deserialize(args)?;
        throw_if_cancelled(cancel, &self.aborted)?;
        let absolute = resolve_to_cwd(&path, &self.cwd)?;
        let language = language_for(&self.languages, &absolute, None);
        let refuser = self.refuser.clone();
        let (language, source) = blocking(cancel, &self.aborted, move || {
            if let Some(refuser) = &refuser {
                refuser.refuse(&absolute)?;
            }
            let language = language?;
            let source = std::fs::read_to_string(&absolute)
                .with_context(|| format!("cannot read {}", absolute.display()))?;
            Ok((language, source))
        })
        .await?;

        let body = match (line, ranges) {
            (Some(line), None) => match block::block_range_at(&source, language, line) {
                Some((start, end)) => format!("{path}:{start}-{end}"),
                None => format!("no block starts on line {line} in {path}"),
            },
            (None, Some(spec)) => {
                let ranges = parse_ranges(&spec)?;
                match block::enclosing_block_boundaries(&source, language, &ranges) {
                    Some(lines) if lines.is_empty() => {
                        "no boundaries between the given ranges".to_owned()
                    }
                    Some(lines) => format!(
                        "boundary lines: {}",
                        lines
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    None => bail!("Cannot find block boundaries: {path} did not parse cleanly"),
                }
            }
            _ => bail!("ast_block takes exactly one of line or ranges"),
        };

        let mut notices = Notices::default();
        let output = notices.truncate_bytes(&body, self.limits, &self.spill);
        Ok(notices.into_result(output))
    }
}

impl AgentTool for AstBlockTool {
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
        Box::pin(self.blocks(args, cancel))
    }
}

/// Runs `work` off the one runtime thread. A cancel returns at once and the thread finishes alone;
/// a result already in hand wins.
async fn blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    aborted: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let handle = tokio::task::spawn_blocking(work);
    tokio::pin!(handle);
    tokio::select! {
        biased;
        joined = &mut handle => joined?,
        () = cancel.cancelled() => {
            match futures_util::future::FutureExt::now_or_never(&mut handle) {
                Some(joined) => joined?,
                None => bail!(aborted.to_owned()),
            }
        }
    }
}

fn block_definition() -> Tool {
    Tool {
        name: "ast_block".to_owned(),
        description: "Find code block boundaries by syntax tree. With line, returns the path:start-end of the outermost block that starts on that 1-based line. With ranges (e.g. \"1-5,9-12\"), returns the lines where a block straddles the given visible ranges, so an excerpt can be widened to whole blocks. Fails on files that do not parse cleanly.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File to inspect." },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line where the block starts." },
                "ranges": { "type": "string", "description": "Comma-separated 1-based inclusive ranges, e.g. \"1-5,9-12\"." }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

