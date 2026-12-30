//! The write tool: create or overwrite one file, creating parent directories. Replacing an
//! existing file needs its whole current text read in this session first, or a file this session
//! wrote or edited. Port of pi's `core/tools/write.ts` at a pinned commit.
//!
//! Cut: `constrainedSampling` and the TUI renderers. Neither has a place in `Tool` yet.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use frank_fmt::truncate::format_size;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::archive;
use crate::conflict::{self, Block, Conflicts};
use crate::device;
use crate::edit_diff::{generate_diff_string, normalize_to_lf};
use crate::env::{self, ChildMail, Entry, Env, Refuser};
use crate::jobs::{Kind, ServiceMode};
use crate::snapshot::SnapshotStore;
use frank_fs::durable_write::durable_write;
use frank_fs::path_utils::resolve_to_cwd;
use frank_machine::host::{FileKind, FileStat, HostBinding};
use frank_sandbox::Sandbox;
use frank_tool_api::card;
use frank_tool_api::dispatch;
use frank_tool_api::file_mutation_queue::{throw_if_cancelled, with_file_mutation_queue};
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("write");

use frank_tool_api::api::{Card, CardBody, ToolDefinition};

pub const ENTRY: Entry = frank_tool_api::api::ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card {
        body: Some(card_body),
        ..Card::NONE
    },
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    let services = &env.host.services;
    let tool = WriteTool::new(
        &env.config.hosts.binding(NAME),
        ToolAllowlist::from_filter(&env.host.filter, env.config.catalog),
        env.text.common.aborted.clone(),
        env.sandbox,
        std::rc::Rc::clone(&services.devices),
        &env.config.tools.read,
        SnapshotStore::new(
            env.scratch_dir,
            &env.config.tools.read,
            &env.config.bash,
            services.session.clone(),
        ),
    )
    .with_diff_context(env.limits.diff_context_lines)
    .with_jobs(services.jobs.clone())
    .with_conflicts(std::sync::Arc::clone(&services.conflicts))
    .with_index(crate::env::refuser(env.host))
    .with_child_mail(services.child_mail.clone())
    .with_warn(services.warn.clone());
    Ok(Some(ToolDefinition {
        tool: Box::new(tool),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str =
    "Create or overwrite files, or message a running child with agent://";

const DESCRIPTION: &str = "Write a file. Other paths: database.db:table inserts a row, :key updates or deletes it; bundle.zip:path replaces or adds a member; conflict://<N> or * replaces the registered merge-conflict block; agent://<child-id> messages a running child; `fr://<name>` runs that device. Replacing a file needs its whole text read first, unless this session wrote it.";

/// Lines of a new file the card previews, and of a streamed write the card shows (`stream_preview`).
pub const PREVIEW_LINES: usize = 20;
/// The most lines either side a replace is diffed at; a larger file shows its head instead.
const DIFF_MAX_LINES: usize = 5_000;

/// What the chat card shows of a file write: its size, whether it made the file or replaced it,
/// and the diff of a replace or the head of a new file. The model reads none of this.
/// Source: a reference harness's write.ts (a preview of the written lines).
fn card_details(before: Option<&[u8]>, content: &str, context_lines: usize) -> Value {
    let lines = content.lines().count();
    let mut details = json!({
        "bytes": content.len(),
        "lines": lines,
        "created": before.is_none(),
    });
    let old = before.and_then(|bytes| std::str::from_utf8(bytes).ok());
    match old {
        Some(old) if old == content => details["unchanged"] = json!(true),
        Some(old) if old.lines().count() <= DIFF_MAX_LINES && lines <= DIFF_MAX_LINES => {
            details["diff"] = json!(
                generate_diff_string(
                    &normalize_to_lf(old),
                    &normalize_to_lf(content),
                    context_lines
                )
                .diff
            );
        }
        _ => {
            let head: Vec<&str> = content.lines().take(PREVIEW_LINES).collect();
            details["preview"] = json!(head.join("\n"));
        }
    }
    details
}

/// The card body of a write: the diff of a replace, or the first lines of the file numbered.
pub fn card_body(details: Option<&Value>) -> Option<CardBody> {
    let details = details?;
    if let Some(diff) = details.get("diff").and_then(Value::as_str) {
        return Some(CardBody::Diff(diff.to_owned()));
    }
    let preview = details.get("preview")?.as_str()?;
    let lines = usize::try_from(details.get("lines")?.as_u64()?).ok()?;
    if lines == 0 {
        return Some(CardBody::Text("(empty file)".to_owned()));
    }
    let shown = preview.split('\n').count();
    let mut text = card::numbered(preview, 1);
    if lines > shown {
        text.push_str(&format!("\n… {} more lines", lines - shown));
    }
    Some(CardBody::Text(text))
}

pub fn sqlite_target(path: &str) -> Result<Option<(&str, &str, Option<&str>)>> {
    let Some((database, selector)) = path.split_once(':') else {
        return Ok(None);
    };
    if ![".db", ".sqlite", ".sqlite3"]
        .iter()
        .any(|suffix| database.ends_with(suffix))
    {
        return Ok(None);
    }
    anyhow::ensure!(
        !selector.contains('?'),
        "SQLite write paths do not support query parameters"
    );
    let (table, key) = match selector.split_once(':') {
        Some((table, key)) => {
            anyhow::ensure!(
                !key.is_empty(),
                "SQLite row writes require a non-empty row key"
            );
            (table, Some(key))
        }
        None => (selector, None),
    };
    anyhow::ensure!(!table.is_empty(), "SQLite write path must target a table");
    Ok(Some((database, table, key)))
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn write_sqlite(path: &Path, table: &str, key: Option<&str>, content: &str) -> Result<String> {
    use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as SqlValue};

    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("cannot open SQLite database {}", path.display()))?;
    let mut statement = db.prepare(&format!("PRAGMA table_info({})", quote_identifier(table)))?;
    let columns = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    anyhow::ensure!(!columns.is_empty(), "SQLite table '{table}' not found");
    let primary: Vec<_> = columns.iter().filter(|(_, pk)| *pk > 0).collect();
    anyhow::ensure!(
        primary.len() <= 1,
        "SQLite table '{table}' has a composite primary key"
    );
    let key_column = primary.first().map_or("rowid", |(name, _)| name.as_str());
    let quoted_table = quote_identifier(table);
    if let Some(key) = key.filter(|_| content.trim().is_empty()) {
        let changed = db.execute(
            &format!(
                "DELETE FROM {quoted_table} WHERE {} = ?",
                quote_identifier(key_column)
            ),
            [key],
        )?;
        return Ok(if changed == 0 {
            format!("No row deleted in {table}")
        } else {
            format!("Deleted row '{key}' in {table}")
        });
    }
    let data: serde_json::Map<String, Value> =
        serde_json::from_str(content).context("SQLite content must be a JSON object")?;
    let mut names = Vec::new();
    let mut values = Vec::new();
    for (name, value) in data {
        anyhow::ensure!(
            columns.iter().any(|(column, _)| column == &name),
            "unknown SQLite column '{name}'"
        );
        names.push(quote_identifier(&name));
        values.push(match value {
            Value::Null => SqlValue::Null,
            Value::Bool(value) => SqlValue::Integer(i64::from(value)),
            Value::Number(value) => match value.as_i64() {
                Some(number) => SqlValue::Integer(number),
                None => SqlValue::Real(value.as_f64().context("invalid SQLite number")?),
            },
            Value::String(value) => SqlValue::Text(value),
            _ => anyhow::bail!("SQLite values must be scalar"),
        });
    }
    if let Some(key) = key {
        anyhow::ensure!(
            !names.is_empty(),
            "SQLite update requires at least one column"
        );
        let assignments = names
            .iter()
            .map(|name| format!("{name} = ?"))
            .collect::<Vec<_>>()
            .join(", ");
        values.push(SqlValue::Text(key.to_owned()));
        let changed = db.execute(
            &format!(
                "UPDATE {quoted_table} SET {assignments} WHERE {} = ?",
                quote_identifier(key_column)
            ),
            params_from_iter(values),
        )?;
        Ok(if changed == 0 {
            format!("No row updated in {table}")
        } else {
            format!("Updated row '{key}' in {table}")
        })
    } else {
        let sql = if names.is_empty() {
            format!("INSERT INTO {quoted_table} DEFAULT VALUES")
        } else {
            format!(
                "INSERT INTO {quoted_table} ({}) VALUES ({})",
                names.join(", "),
                vec!["?"; names.len()].join(", ")
            )
        };
        db.execute(&sql, params_from_iter(values))?;
        Ok(format!("Inserted row into {table}"))
    }
}

#[derive(Deserialize)]
struct Args {
    path: String,
    content: Option<String>,
}

/// The three `proc://` writes: stdin to a service, a stop, or a lifecycle change.
enum ProcWrite {
    Stdin,
    Kill,
    Mode,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Relative or absolute. `proc://` and other forms: `docs://docs/tools.md#write`."
            },
            "content": {
                "type": "string",
                "description": "Text to write, a SQLite row as JSON, a message, or the device's arguments"
            }
        },
        "required": ["path"]
    })
}

pub struct WriteTool {
    /// The host this write lands on, and the directory a relative path resolves under.
    host: HostBinding,
    definition: Tool,
    /// The write bit of the run's gate. A denied write still refuses inside the tool, so a path
    /// that builds the tool without the listing filter keeps the gate.
    allow: ToolAllowlist,
    /// The text a cancelled write fails with, from the text table.
    aborted: String,
    /// Refuses a write outside the working directory.
    sandbox: Sandbox,
    /// The run's `fr://` devices. A `fr://<name>` path runs one instead of writing a file.
    devices: Rc<device::Devices>,
    jobs: Option<Arc<crate::jobs::Jobs>>,
    /// The messaging `agent://<id>` reaches a child through. `None` when the session has no children.
    child_mail: Option<Rc<dyn ChildMail>>,
    /// Where a device warning goes: a legacy `fr://` prefix counts one warning per use.
    warn: Option<crate::env::Warn>,
    /// The blocks `read <path>:conflicts` registered, which `conflict://<N>` resolves.
    conflicts: Arc<Conflicts>,
    /// `read.archiveMemberMaxBytes`: the most one archive member a rewrite expands into memory.
    max_archive_member_bytes: usize,
    /// `read.archiveTotalMaxBytes`: the most decompressed bytes, tar headers included, a rewrite of one tar archive reads into memory.
    archive_total_max_bytes: usize,
    /// `tools.diffContextLines`: the unchanged lines either side of a change in a replace's diff.
    diff_context_lines: usize,
    /// The session index, which no write names. `None` for a host in a process that opens no index.
    index: Option<Refuser>,
    /// What this session has seen of each file. It records writes even with `require_read` off.
    snapshots: SnapshotStore,
    /// `read.requireBeforeWrite`: refuse to replace text this session has not seen.
    require_read: bool,
    /// `read.snapshotMaxBytes`: the most of a file `read` records.
    snapshot_max_bytes: usize,
}

/// The write tool's own allow bit, lifted from old Frank b134a9536
/// `crates/frank_file_tools/src/write_port.rs:18-121`. The run filter is the listing gate; this
/// is the last check before bytes reach the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolAllowlist {
    /// Why the run's filter refuses `write`, `None` when it admits it.
    refusal: Option<&'static str>,
}

impl ToolAllowlist {
    /// The bit the run's filter gives `write`. A deny list entry or a read-only run clears it.
    pub fn from_filter(filter: &dispatch::ToolFilter, catalog: dispatch::Catalog) -> Self {
        Self {
            refusal: filter.refusal(NAME, catalog),
        }
    }

    /// The write bit the run's filter gave this tool: a denied name or a read-only run clears it.
    pub fn check(&self, tool: &str) -> Result<()> {
        match self.refusal {
            None => Ok(()),
            Some(reason) => anyhow::bail!(dispatch::denied(reason, tool)),
        }
    }
}

impl WriteTool {
    pub fn new(
        host: &HostBinding,
        allow: ToolAllowlist,
        aborted: String,
        sandbox: &Sandbox,
        devices: Rc<device::Devices>,
        read: &ReadToolSettings,
        snapshots: SnapshotStore,
    ) -> Self {
        Self {
            host: host.clone(),
            definition: Tool {
                name: "write".to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(),
            },
            allow,
            aborted,
            sandbox: sandbox.clone(),
            devices,
            jobs: None,
            child_mail: None,
            warn: None,
            conflicts: Conflicts::shared(),
            max_archive_member_bytes: read.max_archive_member_bytes,
            archive_total_max_bytes: read.archive_total_max_bytes,
            diff_context_lines: 0,
            index: None,
            snapshots,
            require_read: read.require_before_write,
            snapshot_max_bytes: read.snapshot_max_bytes,
        }
    }

    /// The session index a write refuses to name.
    pub fn with_index(mut self, index: Option<Refuser>) -> Self {
        self.index = index;
        self
    }

    /// `tools.diffContextLines`: unchanged lines either side of a change in a replace's diff.
    pub fn with_diff_context(mut self, lines: usize) -> Self {
        self.diff_context_lines = lines;
        self
    }

    pub fn with_jobs(mut self, jobs: Arc<crate::jobs::Jobs>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    pub fn with_child_mail(mut self, child_mail: Option<Rc<dyn ChildMail>>) -> Self {
        self.child_mail = child_mail;
        self
    }

    pub fn with_warn(mut self, warn: Option<crate::env::Warn>) -> Self {
        self.warn = warn;
        self
    }

    /// The registry `read` registers blocks in and this tool resolves them from.
    pub fn with_conflicts(mut self, conflicts: Arc<Conflicts>) -> Self {
        self.conflicts = conflicts;
        self
    }

    /// The bytes a plain write is about to replace, for the card. With `require_read` on, refuses
    /// to replace a non-empty file whose current text this session has not seen whole.
    async fn replaceable(&self, path: &str, absolute: &Path) -> Result<Option<Vec<u8>>> {
        let host = self.host.host();
        let bytes = match host.read_file(absolute).await {
            Ok(bytes) => bytes,
            // An atomic replace would silently replace a regular file that cannot be read.
            Err(error) => {
                if self.require_read
                    && matches!(
                        host.stat(absolute).await,
                        Ok(Some(FileStat {
                            kind: FileKind::File,
                            ..
                        }))
                    )
                {
                    return Err(error);
                }
                return Ok(None);
            }
        };
        if !self.require_read || bytes.is_empty() {
            return Ok(Some(bytes));
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            bail!(
                "`{path}` already exists ({}, not UTF-8 text) and `read` cannot record it: move or delete it first if it is meant to be replaced",
                format_size(bytes.len())
            );
        };
        if let Some((first, last)) = self.snapshots.unseen(absolute, text).await? {
            let lines = text.lines().count();
            if bytes.len() > self.snapshot_max_bytes {
                bail!(
                    "`{path}` already exists ({}, {lines} line(s)) and is too large for `read` to record: move or delete it first if it is meant to be replaced",
                    format_size(bytes.len())
                );
            }
            if self.shown_by_cat(absolute).await? {
                return Ok(Some(bytes));
            }
            bail!(
                "`{path}` already exists with {lines} line(s) and this session has not seen line(s) {first}-{last} of its current text: read them first (`{path}:{first}-{last}:raw` shows a cut line whole), or change the file with edit"
            );
        }
        Ok(Some(bytes))
    }

    /// Whether a plain `cat` this session ran put all of `absolute`'s current bytes in the
    /// transcript. The other files of that `cat` were shown whole too, so they are recorded.
    async fn shown_by_cat(&self, absolute: &Path) -> Result<bool> {
        let host = self.host.host();
        'calls: for shown in self.snapshots.cat_shown(self.host.cwd(), absolute)? {
            let mut rest = shown.text.as_bytes();
            let mut files = Vec::with_capacity(shown.paths.len());
            for path in &shown.paths {
                let Ok(bytes) = host.read_file(path).await else {
                    continue 'calls;
                };
                let Some(after) = rest.strip_prefix(bytes.as_slice()) else {
                    continue 'calls;
                };
                rest = after;
                files.push((path, bytes));
            }
            if !rest.is_empty() {
                continue;
            }
            for (path, bytes) in files {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    self.note_written(path, text).await;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Records text this session just put in `path`.
    async fn note_written(&self, path: &Path, text: &str) {
        // The bytes are on disk already: a failed note only costs one more read before a later write.
        let _ = self.snapshots.note_written(path, text).await;
    }

    /// A `proc://` write. `<id>/kill` stops a job or service, `<id>` sends stdin to a named
    /// service, and `<id>/mode` sets a service's lifecycle.
    async fn write_proc(&self, rest: &str, content: Option<String>) -> Result<AgentToolResult> {
        let jobs = self
            .jobs
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("proc:// requires a running tool session"))?;
        let (id, action) = match rest.strip_suffix("/kill") {
            Some(id) => (id, ProcWrite::Kill),
            None => match rest.strip_suffix("/mode") {
                Some(id) => (id, ProcWrite::Mode),
                None => (rest, ProcWrite::Stdin),
            },
        };
        if id.is_empty() || id == "." || id == ".." || id.contains('/') {
            anyhow::bail!("invalid process id: {id}");
        }
        let text = match action {
            ProcWrite::Kill => {
                let kind = jobs
                    .summaries()
                    .into_iter()
                    .find(|summary| summary.id == id)
                    .map(|summary| summary.kind);
                jobs.kill(id)?;
                match kind {
                    Some(Kind::Service) => format!("Stopped service {id}"),
                    _ => format!("Cancelled background job {id}"),
                }
            }
            ProcWrite::Mode => {
                let content =
                    content.ok_or_else(|| anyhow::anyhow!("content is required for a mode"))?;
                let mode = ServiceMode::parse(&content).ok_or_else(|| {
                    anyhow::anyhow!(
                        "proc://{id}/mode takes persist or session, got {:?}",
                        content.trim()
                    )
                })?;
                jobs.set_mode(id, mode)?;
                match mode {
                    ServiceMode::Persist => {
                        format!(
                            "Service {id} is persistent: it stays running when the session ends"
                        )
                    }
                    ServiceMode::Session => {
                        format!("Service {id} is session-scoped: it is stopped with its session")
                    }
                }
            }
            ProcWrite::Stdin => {
                let content = content.ok_or_else(|| {
                    anyhow::anyhow!("content is required to write a service's stdin")
                })?;
                let written = jobs.send_stdin(id, &content).await?;
                format!("Wrote {written} bytes to the stdin of service {id}")
            }
        };
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: false,
            terminate: false,
        })
    }

    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let cancel = signals.cancel;
        let sandbox = self.sandbox.for_call(call_id);
        self.allow.check(NAME.as_str())?;
        let Args { path, content } = Args::deserialize(args)?;
        let canonical = device::canonical(&path, self.warn.as_deref());
        if let Some(name) = canonical.strip_prefix(frank_tool_api::prefix::URL_PREFIX) {
            return self
                .device(
                    call_id,
                    name,
                    content.as_deref().unwrap_or_default(),
                    signals,
                    on_update,
                )
                .await;
        }
        if let Some(rest) = path.strip_prefix("proc://") {
            return self.write_proc(rest, content).await;
        }
        if let Some(id) = path.strip_prefix("agent://") {
            let Some(content) = content.filter(|text| !text.trim().is_empty()) else {
                anyhow::bail!("agent:// requires a child id and non-empty content");
            };
            if id.is_empty() || id.contains('/') {
                anyhow::bail!("agent:// requires a child id and non-empty content");
            }
            let child_mail = self
                .child_mail
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no child agents in this session"))?;
            let write_mark = child_mail.write_mark();
            let sent = child_mail.message_child(id, &content).await?;
            child_mail.persisted(write_mark, id).await.map_err(anyhow::Error::msg)?;
            return Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent { text: sent })],
                details: None,
                is_error: false,
                terminate: false,
            });
        }
        if let Some(target) = conflict::parse_target(&path)? {
            if target.scope.is_some() {
                bail!(
                    "a conflict URI scope is read-only: read `{path}` to inspect that side, then write `conflict://{}` with the chosen content or a shorthand line such as `@ours`",
                    target.id.map_or("*".to_owned(), |id| id.to_string())
                );
            }
            let content = content
                .ok_or_else(|| anyhow::anyhow!("content is required to resolve a conflict"))?;
            return self.write_conflict(target, &content, cancel, &sandbox).await;
        }
        crate::addr::refuse_write(&path)?;
        let content =
            content.ok_or_else(|| anyhow::anyhow!("content is required for file writes"))?;
        if let Some(target) = archive::target_of(&path) {
            let target = target?;
            self.host.check_write(&env::SandboxPolicy(&sandbox), &target.archive)?;
            let absolute = resolve_to_cwd(&target.archive, self.host.cwd())?;
            if env::holds(self.index.as_ref(), &absolute) {
                bail!(
                    "`{}` is the session index database; no tool writes it",
                    target.archive
                );
            }
            let (cancel, aborted) = (cancel.clone(), self.aborted.clone());
            let max_member = self.max_archive_member_bytes;
            let max_total = self.archive_total_max_bytes;
            return detached_mutation(absolute.clone(), async move {
                throw_if_cancelled(&cancel, &aborted)?;
                tokio::task::spawn_blocking(move || -> Result<AgentToolResult> {
                    let receipt = archive::write_member(
                        &absolute,
                        &target,
                        content.as_bytes(),
                        max_member,
                        max_total,
                    )?;
                    let verb = if receipt.replaced {
                        "Replaced"
                    } else {
                        "Added"
                    };
                    Ok(frank_tool_api::output::text_result(format!(
                        "{verb} {} bytes as {} in {} ({} member(s))",
                        receipt.bytes, target.member, target.archive, receipt.members
                    )))
                })
                .await?
            })
            .await;
        }
        let sqlite = sqlite_target(&path)?;
        let target = sqlite.as_ref().map_or(path.as_str(), |(db, _, _)| *db);
        self.host.check_write(&env::SandboxPolicy(&sandbox), target)?;
        let absolute = resolve_to_cwd(target, self.host.cwd())?;
        if env::holds(self.index.as_ref(), &absolute) {
            bail!("`{target}` is the session index database; no tool writes it");
        }

        if let Some((_, table, key)) = sqlite {
            let (table, key) = (table.to_owned(), key.map(str::to_owned));
            let (cancel, aborted) = (cancel.clone(), self.aborted.clone());
            return detached_mutation(absolute.clone(), async move {
                throw_if_cancelled(&cancel, &aborted)?;
                let receipt = tokio::task::spawn_blocking(move || {
                    write_sqlite(&absolute, &table, key.as_deref(), &content)
                })
                .await??;
                Ok(frank_tool_api::output::text_result(receipt))
            })
            .await;
        }

        with_file_mutation_queue(&absolute, async {
            throw_if_cancelled(cancel, &self.aborted)?;
            let before = self.replaceable(&path, &absolute).await?;
            self.host
                .host()
                .write_file(&absolute, content.as_bytes())
                .await?;
            self.note_written(&absolute, &content).await;
            throw_if_cancelled(cancel, &self.aborted)?;

            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: format!("Successfully wrote to {path}"),
                })],
                details: Some(card_details(
                    before.as_deref(),
                    &content,
                    self.diff_context_lines,
                )),
                is_error: false,
                terminate: false,
            })
        })
        .await
    }

    /// Runs the `fr://<name>` device `content` names, or answers its docs when `content` is empty,
    /// `?` or `help`. A name no device answers lists what is mounted.
    async fn device(
        &self,
        call_id: &str,
        name: &str,
        content: &str,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let name = name.trim().trim_matches('/');
        let Some(device) = self.devices.get(name) else {
            anyhow::bail!(self.devices.refusal(name));
        };
        if device::DeviceTool::wants_docs(content) {
            return Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: device.docs(),
                })],
                details: None,
                is_error: false,
                terminate: false,
            });
        }
        device.run(call_id, content, signals, on_update).await
    }
}

/// Runs `op` in `path`'s mutation queue on a task of its own. The agent loop drops a cancelled
/// call, and a dropped call would release the queue while its write still runs on a blocking
/// thread.
async fn detached_mutation<T: 'static>(
    path: PathBuf,
    op: impl Future<Output = Result<T>> + 'static,
) -> Result<T> {
    tokio::task::spawn_local(async move { with_file_mutation_queue(&path, op).await })
        .await
        .context("the write task failed")?
}

fn read_source(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn write_source(path: &Path, text: &str) -> Result<()> {
    durable_write(path, text.as_bytes()).with_context(|| format!("cannot write {}", path.display()))
}

/// What a resolved block reports: its id, the file line range it replaced, and any echo it ate.
fn receipt(block: &Block, dropped: usize) -> String {
    let (start, end) = (block.start + 1, block.end + 1);
    let range = if start == end {
        format!("line {start}")
    } else {
        format!("lines {start}-{end}")
    };
    let mut text = format!(
        "Resolved conflict #{} at {range} in {}.",
        block.id, block.display
    );
    if dropped > 0 {
        text.push_str(&format!(
            "\nNote: dropped {dropped} replacement line(s) that repeated code beside the region; the surrounding lines stay in place."
        ));
    }
    text
}

impl WriteTool {
    /// `write conflict://<N>` and `write conflict://*`: replace the recorded marker region, or a
    /// chosen side of it, leaving every line around the region where it is.
    async fn write_conflict(
        &self,
        target: conflict::Target,
        content: &str,
        cancel: &CancellationToken,
        sandbox: &Sandbox,
    ) -> Result<AgentToolResult> {
        match target.id {
            Some(id) => {
                let block = self.conflicts.get(id).ok_or_else(|| {
                    anyhow::anyhow!(
                        "conflict #{id} is not registered in this session: `read <path>:conflicts` registers a file's blocks and prints their ids"
                    )
                })?;
                let receipt = self.resolve_one(&block, content, cancel, sandbox).await?;
                Ok(frank_tool_api::output::text_result(receipt))
            }
            None => self.resolve_all(content, cancel, sandbox).await,
        }
    }

    async fn resolve_one(
        &self,
        block: &Block,
        content: &str,
        cancel: &CancellationToken,
        sandbox: &Sandbox,
    ) -> Result<String> {
        sandbox.check_write(&block.display)?;
        env::refuse(self.index.as_ref(), &block.path)?;
        let expanded = conflict::expand(content, block)?;
        let block = block.clone();
        let snapshots = self.snapshots.clone();
        let conflicts = Arc::clone(&self.conflicts);
        let (cancel, aborted) = (cancel.clone(), self.aborted.clone());
        detached_mutation(block.path.clone(), async move {
            throw_if_cancelled(&cancel, &aborted)?;
            let region = block.clone();
            let (text, splice) = tokio::task::spawn_blocking(move || -> Result<_> {
                let source = read_source(&region.path)?;
                let (text, splice) = conflict::splice(&source, &region, &expanded)?;
                write_source(&region.path, &text)?;
                Ok((text, splice))
            })
            .await??;
            // The bytes are on disk already: a failed note only costs one more read later.
            let _ = snapshots.note_written(&block.path, &text).await;
            conflicts.remove(block.id);
            conflicts.prune(&block.path, &text);
            Ok(receipt(&block, splice.dropped))
        })
        .await
    }

    /// Every registered block, or only the ones a `<id>: @side` directive names. A file whose
    /// splice fails is left untouched and its blocks stay registered for a retry.
    async fn resolve_all(
        &self,
        content: &str,
        cancel: &CancellationToken,
        sandbox: &Sandbox,
    ) -> Result<AgentToolResult> {
        let registered = self.conflicts.all();
        if registered.is_empty() {
            bail!(
                "`conflict://*` has nothing to resolve: no conflict block is registered. `read <path>:conflicts` registers a file's blocks first."
            );
        }
        let directives = conflict::parse_directives(content)?;
        if let Some(directives) = &directives {
            let unknown: Vec<u32> = directives
                .iter()
                .map(|directive| directive.id)
                .filter(|id| !registered.iter().any(|block| block.id == *id))
                .collect();
            if !unknown.is_empty() {
                let known = registered
                    .iter()
                    .map(|block| format!("#{}", block.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "the bulk block names unregistered conflict id(s) {}; registered: {known}",
                    unknown
                        .iter()
                        .map(|id| format!("#{id}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        let selected: Vec<Block> = match &directives {
            Some(directives) => registered
                .into_iter()
                .filter(|block| directives.iter().any(|directive| directive.id == block.id))
                .collect(),
            None => registered.clone(),
        };

        let mut by_file: std::collections::BTreeMap<PathBuf, Vec<Block>> =
            std::collections::BTreeMap::new();
        for block in selected {
            by_file.entry(block.path.clone()).or_default().push(block);
        }

        let mut resolved: Vec<(u32, usize)> = Vec::new();
        let mut failures = Vec::new();
        for (path, mut blocks) in by_file {
            blocks.sort_by_key(|block| std::cmp::Reverse(block.start));
            sandbox.check_write(&blocks[0].display)?;
            match self
                .resolve_file(&path, &blocks, &directives, content, cancel)
                .await
            {
                Ok(mine) => resolved.extend(mine),
                Err(error) => failures.push(format!("{}: {error:#}", blocks[0].display)),
            }
        }

        let dropped: usize = resolved.iter().map(|(_, dropped)| dropped).sum();
        let mut text = format!("Resolved {} conflict block(s).", resolved.len());
        if dropped > 0 {
            text.push_str(&format!(
                "\nNote: dropped {} replacement line(s) that repeated code beside a region; the surrounding lines stay in place.",
                dropped
            ));
        }
        if directives.is_some() {
            let remaining = self.conflicts.all();
            if !remaining.is_empty() {
                let ids = remaining
                    .iter()
                    .map(|block| format!("#{}", block.id))
                    .collect::<Vec<_>>();
                text.push_str(&format!(
                    "\n{} block(s) still registered: {}. Resolve them with another `conflict://*` write.",
                    ids.len(),
                    ids.join(", ")
                ));
            }
        }
        if !failures.is_empty() {
            text.push_str(&format!(
                "\n{} file(s) left untouched and still registered:",
                failures.len()
            ));
            for failure in &failures {
                text.push_str(&format!("\n  {failure}"));
            }
        }
        if resolved.is_empty() {
            bail!(text);
        }
        Ok(frank_tool_api::output::text_result(text))
    }

    async fn resolve_file(
        &self,
        path: &Path,
        blocks: &[Block],
        directives: &Option<Vec<conflict::Directive>>,
        content: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<(u32, usize)>> {
        env::refuse(self.index.as_ref(), path)?;
        let file = path.to_path_buf();
        let (blocks, directives) = (blocks.to_vec(), directives.clone());
        let content = content.to_owned();
        let snapshots = self.snapshots.clone();
        let conflicts = Arc::clone(&self.conflicts);
        let (cancel, aborted) = (cancel.clone(), self.aborted.clone());
        detached_mutation(file.clone(), async move {
            throw_if_cancelled(&cancel, &aborted)?;
            let target = file.clone();
            let (text, resolved) = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut text = read_source(&target)?;
                let mut resolved = Vec::with_capacity(blocks.len());
                for block in &blocks {
                    let chosen = match &directives {
                        Some(directives) => directives
                            .iter()
                            .find(|directive| directive.id == block.id)
                            .map_or(content.as_str(), |directive| directive.token.as_str()),
                        None => content.as_str(),
                    };
                    let expanded = conflict::expand(chosen, block)?;
                    let (next, splice) = conflict::splice(&text, block, &expanded)?;
                    text = next;
                    resolved.push((block.id, splice.dropped));
                }
                write_source(&target, &text)?;
                Ok((text, resolved))
            })
            .await??;
            // The bytes are on disk already: a failed note only costs one more read later.
            let _ = snapshots.note_written(&file, &text).await;
            for (id, _) in &resolved {
                conflicts.remove(*id);
            }
            conflicts.prune(&file, &text);
            Ok(resolved)
        })
        .await
    }
}

impl AgentTool for WriteTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        // A caller with no steering channel (a hook) gets a steer token that never fires.
        let never = CancellationToken::new();
        let no_note = OnceLock::new();
        Box::pin(async move {
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(call_id, args, signals, on_update).await
        })
    }

    /// A `fr://` device gets both signals, as a direct call of its tool would.
    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, signals, on_update))
    }
}

