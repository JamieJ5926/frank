//! The `read` tool: a file's text, cut to the configured line and byte limits, or the image
//! block a PNG, JPEG, GIF or WebP file becomes for a model that takes image input. Port of pi's
//! `core/tools/read.ts` at a pinned commit. A non-UTF-8 file that is not one of those four
//! image formats is an error result naming the path.
//!
//! Source: earlier Frank crates/frank_file_tools/src/read_port.rs at b134a9536, lines 10-106
//! (`visible_width`, `copy_escape`, `truncate_visible`) and lines 508-522 (`read_multi` framing);
//! earlier Frank crates/frank_tools/src/lib.rs at b134a9536, lines 1138-1254 (`read_tool_entry`
//! multi-path recovery, `strip_outer_double_quotes`, `split_read_semicolon`,
//! `unescape_read_semicolon`).

use std::borrow::Cow;
use std::future::ready;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail, ensure};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::{TruncatedBy, TruncationResult, format_size, truncate_head};
use frank_fs::path_utils::{Selector, resolve_read_path, split_selector};
use frank_machine::host::bash_config::BashConfig;
use frank_machine::host::{HostBinding, LineWindow, LineWindowSpec, fits, truncate_visible};
use frank_sandbox::Sandbox;
use frank_settings::tool_tuning::ToolTuning;
use frank_tool_api::api::{Card, ReadScope, ToolDefinition, ToolEntry};
use frank_tool_api::doc_lookup::DocLookup;
use frank_tool_api::spill::{RESULT_PAGE_BYTES, Spill, SpillConfig, is_result_handle};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{ImageContent, JsonObject, TextContent, Tool, ToolName, UserContent};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::addr::{self, AddrCtx, AddrSources, Split};
use crate::conflict::{self, Conflicts};
use crate::device::{self, Devices};
use crate::env::{AddrScheme, Env, Refuser, Summarizer};
use crate::image;
use crate::jobs::Jobs;
use crate::read_formats;
use crate::snapshot::{Session, SnapshotStore};

mod load;
mod select;
mod split;

use load::{Gate, Loaded};
use select::{raw_window, sed_line, select_lines};
pub(crate) use split::split_read_semicolon;

pub const NAME: ToolName = ToolName::new("read");

/// The `read` tool's prompt line and guideline (pi's `readToolSystemPromptContribution`).
const READ_SNIPPET: &str = "Read file contents";

/// The line `jobs` lists a background read by: the path it opened.
fn task_command(args: &JsonObject) -> String {
    let path = args.get("path").and_then(Value::as_str).unwrap_or("a path");
    format!("read {path}")
}

pub const ENTRY: crate::env::Entry = ToolEntry {
    name: NAME,
    build,
    read_only: true,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    let services = &env.host.services;
    let tool = ReadTool::new(
        &env.config.hosts.binding(NAME),
        env.limits,
        ReadSources {
            tools: &env.config.tools,
            sources: AddrSources::new(env.agent_dir)
                .with_cwd(env.cwd)
                .with_jobs(services.jobs.clone()),
            summarizer: services.summarizer.clone(),
            url_reader: services.url_reader.clone(),
            docs: services.docs.clone(),
            schemes: services.schemes.clone(),
            devices: Rc::clone(&services.devices),
            conflicts: Arc::clone(&services.conflicts),
            index: crate::env::refuser(env.host),
            warn: services.warn.clone(),
            local_root: env.local_root,
            read_scope: Arc::clone(&env.host.read_scope),
            images: env.host.images,
            factory: env.config.factory,
            research_online: env.config.research_online,
            session: services.session.clone(),
        },
        &env.config.bash,
        env.scratch_dir,
        env.text.common.aborted.clone(),
        env.sandbox,
    )
    .with_jobs(
        env.host.services.jobs.clone(),
        env.async_threshold_secs,
        env.jobs_active,
        env.lane_without_yield,
    );
    Ok(Some(ToolDefinition {
        tool: Box::new(tool),
        prompt_snippet: Some(READ_SNIPPET),
    }))
}

#[derive(Clone)]
pub struct ReadTool {
    /// The host this read opens on, and the directory a relative path resolves under.
    host: HostBinding,
    limits: ToolLimits,
    /// The spill files bash and the search tools write. Those tools report a spill file by its
    /// bare name only, so `read` maps that name back to the directory here.
    spill: Spill,
    /// Records what each read showed, so `edit` can check its anchors against it.
    snapshots: SnapshotStore,
    /// The address schemes' sources: the agent directory, the cwd and the jobs `proc` reads.
    sources: AddrSources,
    /// The address schemes a pack adds to `read`, and the docs seam `docs://` reads through.
    schemes: Vec<Rc<dyn AddrScheme>>,
    docs: Option<Rc<dyn DocLookup>>,
    /// The devices `fr://` reads through, and the warning a device deprecation prints to.
    devices: Rc<Devices>,
    warn: Option<crate::env::Warn>,
    local_root: PathBuf,
    max_line_width: usize,
    summary_body_lines: u32,
    summary_comment_lines: u32,
    /// The longest edge an attached image is scaled to, and the largest file it may come from.
    max_image_dimension: u32,
    max_image_bytes: usize,
    /// `read.snapshotMaxBytes`: a plain file larger than this streams its window, and gets no snapshot.
    snapshot_max_bytes: usize,
    max_image_block_bytes: usize,
    /// `read.archiveMemberMaxBytes`: most bytes of one zip or tar member a `read` expands into memory.
    max_archive_member_bytes: usize,
    /// `read.jpegQuality`: the quality an attached JPEG is re-encoded at once scaled down.
    jpeg_quality: u8,
    /// `read.sqliteRowsMax`: most rows one SQLite read returns.
    sqlite_rows_max: usize,
    /// Whether the active model takes image input. A text-only model gets the note alone.
    images: bool,
    /// The code outline `read summary` folds a file with. `None` leaves `summary` to the no-language text.
    summarizer: Option<Rc<dyn Summarizer>>,
    /// The `webfetch` tool an http(s) URL is handed to. `None` refuses those reads.
    url_reader: Option<Rc<dyn AgentTool>>,
    /// The paths outside the cwd this run may open.
    read_scope: Arc<ReadScope>,
    /// Built once: the description carries the configured limits, and `definition` returns a
    /// reference.
    definition: Tool,
    /// The text a cancelled read fails with, from the text table.
    aborted: String,
    /// Refuses a relative path that escapes the working directory.
    sandbox: Sandbox,
    /// The merge-conflict blocks this session has surfaced, which `write conflict://<N>` resolves.
    conflicts: Arc<Conflicts>,
    /// Whether the run has the factory on, so a playbook read renders its factory blocks.
    factory: bool,
    /// Whether the run has online research on, so a playbook read renders its researchOnline blocks.
    research_online: bool,
    /// The session index; `read` refuses its database and sidecars.
    index: Option<Refuser>,
    /// The run's job registry and the `bash.asyncThresholdSecs` window. A read that outlives the
    /// window moves to a background job, as a bash command does: `jobs` reads it and its result
    /// arrives as a message. `None` keeps every read in the call.
    jobs: Option<Arc<Jobs>>,
    async_threshold_secs: f64,
    jobs_active: bool,
    lane_without_yield: bool,
}

/// What one read answers from: the `read` settings, the summarizer `summary` folds by, the
/// webfetch an http(s) URL goes to, the address schemes and their sources, the devices and
/// conflicts the run shares, the paths outside the cwd it may open, and whether the active model
/// takes image input. They travel together because every one of them comes from the same run.
pub struct ReadSources<'a> {
    pub tools: &'a ToolTuning,
    pub sources: AddrSources,
    pub summarizer: Option<Rc<dyn Summarizer>>,
    pub url_reader: Option<Rc<dyn AgentTool>>,
    pub docs: Option<Rc<dyn DocLookup>>,
    pub schemes: Vec<Rc<dyn AddrScheme>>,
    pub devices: Rc<Devices>,
    pub conflicts: Arc<Conflicts>,
    pub index: Option<Refuser>,
    pub warn: Option<crate::env::Warn>,
    pub local_root: &'a Path,
    pub read_scope: Arc<ReadScope>,
    pub images: bool,
    /// Whether the run has the factory on, so a playbook read renders its factory blocks.
    pub factory: bool,
    /// Whether the run has online research on, so a playbook read renders its researchOnline blocks.
    pub research_online: bool,
    /// Whose reads the snapshot store records.
    pub session: Session,
}

impl ReadTool {
    pub fn new(
        host: &HostBinding,
        limits: ToolLimits,
        sources: ReadSources<'_>,
        bash: &BashConfig,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
    ) -> Self {
        Self {
            host: host.clone(),
            limits,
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
            snapshots: SnapshotStore::new(scratch_dir, &sources.tools.read, bash, sources.session),
            sources: sources.sources,
            schemes: sources.schemes,
            docs: sources.docs,
            devices: sources.devices,
            warn: sources.warn,
            max_line_width: sources.tools.read.max_line_width,
            summary_body_lines: sources.tools.read.summary_body_lines,
            summary_comment_lines: sources.tools.read.summary_comment_lines,
            max_image_dimension: sources.tools.read.max_image_dimension,
            max_image_bytes: sources.tools.read.max_image_bytes,
            snapshot_max_bytes: sources.tools.read.snapshot_max_bytes,
            max_image_block_bytes: sources.tools.read.max_image_block_bytes,
            max_archive_member_bytes: sources.tools.read.max_archive_member_bytes,
            jpeg_quality: sources.tools.read.jpeg_quality,
            sqlite_rows_max: sources.tools.read.sqlite_rows_max,
            images: sources.images,
            summarizer: sources.summarizer,
            url_reader: sources.url_reader,
            definition: definition(limits, sources.tools.read.max_line_width),
            aborted,
            local_root: sources.local_root.to_path_buf(),
            read_scope: sources.read_scope,
            sandbox: sandbox.clone(),
            conflicts: sources.conflicts,
            factory: sources.factory,
            research_online: sources.research_online,
            index: sources.index,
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

    /// An owned copy of what admits a file, for a blocking thread.
    fn gate(&self) -> Gate {
        Gate {
            index: self.index.clone(),
            scope: Arc::clone(&self.read_scope),
            cwd: self.host.cwd().to_path_buf(),
        }
    }

    /// The result of a blocking task. The refusal's stats and the file I/O run there, because on
    /// the daemon's one runtime thread they would stall every session. A cancel returns at once
    /// and the task finishes alone.
    async fn join_read<T>(
        &self,
        task: JoinHandle<Result<T>>,
        cancel: &CancellationToken,
    ) -> Result<T> {
        tokio::pin!(task);
        tokio::select! {
            biased;
            joined = &mut task => {
                Ok(joined.map_err(|error| anyhow!("read failed: {error}"))??)
            }
            () = cancel.cancelled() => {
                if let Some(joined) = futures_util::future::FutureExt::now_or_never(&mut task) {
                    return joined.map_err(|error| anyhow!("read failed: {error}"))?;
                }
                bail!(self.aborted.clone())
            }
        }
    }

    /// The context the address schemes read through. `sources` is the agent directory, the cwd
    /// and the jobs `proc` reads; `devices` are the run's `fr://` devices.
    fn addr_ctx(&self) -> AddrCtx<'_> {
        AddrCtx {
            local_root: &self.local_root,
            spill: &self.spill,
            sources: Some(&self.sources),
            devices: Some(&self.devices),
            docs: self.docs.as_deref(),
        }
    }

    /// One page of a spilled tool result: page 1 unless `page` names another. The notice states the
    /// page count, so the model knows what a `page` argument can still reach.
    async fn result_page(
        &self,
        handle: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let page = match args.get("page") {
            None => 1,
            Some(value) => value
                .as_u64()
                .filter(|page| *page >= 1)
                .context("`page` must be a positive integer")?,
        };
        let spill = self.spill.clone();
        let index = self.index.clone();
        let name = handle.to_owned();
        let task = tokio::task::spawn_blocking(move || {
            if let Some(path) = spill.handle_path(&name) {
                crate::env::refuse(index.as_ref(), &path)?;
            }
            let count = spill
                .page_count(&name, RESULT_PAGE_BYTES)?
                .with_context(|| format!("{name} names no spilled result"))?;
            ensure!(
                count >= 1,
                "{name} holds no bytes, so it has no page to read"
            );
            ensure!(
                page as usize <= count,
                "{name} has {count} page(s) of {RESULT_PAGE_BYTES} bytes; page {page} is past the end"
            );
            let offset = (page as usize - 1) * RESULT_PAGE_BYTES;
            // Read past both edges, so a character that straddles one is whole on the page it
            // starts on.
            let from = offset.saturating_sub(3);
            let lead = offset - from;
            let mut bytes = spill
                .page(&name, from, lead + RESULT_PAGE_BYTES + 3)?
                .unwrap_or_default();
            bytes.truncate(char_edge(&bytes, lead + RESULT_PAGE_BYTES));
            bytes.drain(..char_edge(&bytes, lead));
            Ok((count, bytes))
        });
        let (count, bytes) = self.join_read(task, cancel).await?;
        let text = format!(
            "{}\n\n[{handle} page {page} of {count}]",
            String::from_utf8_lossy(&bytes)
        );
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(json!({
                "page": page,
                "pages": count,
                "pageBytes": RESULT_PAGE_BYTES,
            })),
            is_error: false,
            terminate: false,
        })
    }

    async fn read_file(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .context("`path` must be a string")?;
        let window = Window {
            offset: optional_u64(args, "offset")?,
            limit: optional_u64(args, "limit")?,
            summary: optional_bool(args, "summary")?,
        };

        if let Ok(Split::File {
            path: file,
            selector: None,
        }) = addr::split(path, self.docs.is_some(), &self.schemes)
            && is_result_handle(&file)
        {
            return self.result_page(&file, args, cancel).await;
        }
        let paths = self.named_paths(path).await;
        let (text, details, image) = match paths.as_slice() {
            [only] => {
                let entry = self.read_entry(only, window, cancel).await?;
                (entry.text, entry.details, entry.image)
            }
            _ => (self.read_many(&paths, window, cancel).await?, None, None),
        };
        let mut content = vec![UserContent::Text(TextContent { text })];
        content.extend(image.map(UserContent::Image));
        Ok(AgentToolResult {
            content,
            details,
            is_error: false,
            terminate: false,
        })
    }

    /// The paths one call names. A whole string that names an existing path is one path.
    /// Otherwise it splits on unescaped `;`, or on whitespace when every part names a file.
    async fn named_paths(&self, path: &str) -> Vec<String> {
        if self.names_path(path).await {
            return vec![path.to_owned()];
        }
        let parts = split_read_semicolon(path);
        if parts.len() >= 2 {
            return parts;
        }
        let words: Vec<String> = path.split_whitespace().map(str::to_owned).collect();
        let mut every_word_names_a_file = words.len() >= 2;
        for word in &words {
            if !every_word_names_a_file || !self.names_path(word).await {
                every_word_names_a_file = false;
                break;
            }
        }
        if every_word_names_a_file {
            return words;
        }
        // One part is the path with its outer quotes and escaped `;` resolved.
        if parts.len() == 1 {
            parts
        } else {
            vec![path.to_owned()]
        }
    }

    /// Whether `text` names an existing file, bare or with a trailing selector.
    async fn names_path(&self, text: &str) -> bool {
        match split_selector(text) {
            Ok((base, Some(_))) if self.exists(base.as_str()).await => true,
            _ => self.exists(text).await,
        }
    }

    /// Whether one candidate names something the host has.
    async fn exists(&self, candidate: &str) -> bool {
        let Ok(path) = resolve_read_path(candidate, self.host.cwd()) else {
            return false;
        };
        self.host
            .host()
            .stat(&path)
            .await
            .is_ok_and(|stat| stat.is_some())
    }

    /// Each path's read in turn, under a `Note` line. A path that fails is named in its place.
    async fn read_many(
        &self,
        paths: &[String],
        window: Window,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let mut out = vec![format!(
            "Note: interpreted as {} paths: {}",
            paths.len(),
            paths.join(", ")
        )];
        for path in paths {
            out.push(String::new());
            match self.read_entry(path, window, cancel).await {
                // One result carries one image block, so an image in a multi-path read prints the
                // note that says to read it alone.
                Ok(entry) if entry.image.is_some() => out.push(format!(
                    "[Image {path}: read it in its own call to attach it]"
                )),
                Ok(entry) => out.push(entry.text),
                Err(error) if cancel.is_cancelled() => return Err(error),
                Err(error) => out.push(format!("[Could not read {path}: {error:#}]")),
            }
        }
        Ok(out.join("\n"))
    }

    /// One image file's read. A model that takes image input gets a note and the pixels scaled
    /// to fit `read.maxImageDimension`; a text-only model gets the note alone, since no provider
    /// carries an image block to it.
    fn image_entry(
        &self,
        path: &str,
        absolute: &Path,
        selector: Option<&Selector>,
        bytes: &[u8],
        probe: image::Probe,
    ) -> Result<Entry> {
        let about = format!("{} {}x{}", probe.mime_type, probe.width, probe.height);
        if selector.is_some() {
            bail!("{path} is an image ({about}); it has no lines to select");
        }
        ensure!(
            bytes.len() <= self.max_image_bytes,
            "{path} is {}, over the {} `read.maxImageBytes` limit",
            format_size(bytes.len()),
            format_size(self.max_image_bytes)
        );
        let shown = display_path(self.host.cwd(), absolute);
        let size = format_size(bytes.len());
        if !self.images {
            return Ok(Entry {
                text: format!(
                    "[Image {shown}: {about}, {size}. The active model does not take image input, so the image was not attached.]"
                ),
                details: Some(json!({
                    "image": {
                        "mimeType": probe.mime_type,
                        "width": probe.width,
                        "height": probe.height,
                        "bytes": bytes.len(),
                        "attached": false,
                    }
                })),
                image: None,
            });
        }
        let attached = image::attach(
            bytes,
            &probe,
            self.max_image_dimension,
            self.max_image_block_bytes,
            self.jpeg_quality,
        )
        .with_context(|| format!("cannot attach {path}"))?;
        let sent = format_size(attached.bytes);
        let text = if (attached.width, attached.height) == (probe.width, probe.height) {
            format!(
                "[Image {shown}: {} {}x{}, {sent}]",
                attached.mime_type, attached.width, attached.height
            )
        } else {
            let scale = f64::from(probe.width) / f64::from(attached.width);
            format!(
                "[Image {shown}: {} {}x{}, shown at {}x{}, {sent}. Multiply coordinates by {scale:.2} to map to the original image.]",
                attached.mime_type, probe.width, probe.height, attached.width, attached.height
            )
        };
        Ok(Entry {
            text,
            details: Some(json!({
                "image": {
                    "mimeType": attached.mime_type,
                    "width": attached.width,
                    "height": attached.height,
                    "originalWidth": probe.width,
                    "originalHeight": probe.height,
                    "bytes": attached.bytes,
                    "attached": true,
                }
            })),
            image: Some(ImageContent {
                data: attached.data,
                mime_type: attached.mime_type.to_owned(),
            }),
        })
    }

    async fn read_entry(
        &self,
        path: &str,
        window: Window,
        cancel: &CancellationToken,
    ) -> Result<Entry> {
        let canonical = device::canonical(path, self.warn.as_deref());
        let path: &str = &canonical;
        if let Some(target) = conflict::parse_target(path)? {
            return self.read_conflict(target, window);
        }
        let split = if [".sqlite:", ".sqlite3:", ".db:", ".db3:"]
            .iter()
            .any(|ext| path.to_ascii_lowercase().contains(ext))
            && path
                .rsplit(':')
                .next()
                .is_some_and(|key| key.chars().all(|c| c.is_ascii_digit()))
        {
            Split::File {
                path: path.to_owned(),
                selector: None,
            }
        } else {
            addr::split(path, self.docs.is_some(), &self.schemes)?
        };
        if cancel.is_cancelled() {
            bail!(self.aborted.clone());
        }
        let (source, selector, origin, sed_file) = match &split {
            Split::Address { selector, .. } => {
                // Served by the pack that mounted the scheme, or else by its base table entry.
                let origin = addr::address_source(&split, &self.schemes, &self.addr_ctx())?;
                // The file an address names is refused before it is read, as a path is: `local://`,
                // `vault://` and the other file schemes can reach the index.
                if let Some(path) = origin.as_ref() {
                    crate::env::refuse(self.index.as_ref(), path)?;
                }
                let source = addr::address_read(&split, &self.schemes, &self.addr_ctx()).await?;
                // A `builtin:` origin names no file on disk, so the over-limit hint cannot point `sed` at it.
                let sed_file = origin
                    .as_ref()
                    .filter(|path| path.is_file())
                    .map(|path| path.display().to_string());
                (source, selector, origin, sed_file)
            }
            Split::File {
                path: file,
                selector,
            } => {
                let spill = self.spill.handle_path(&file);
                // The bare canonical `playbooks/<file>.md` reads the run's playbook of that
                // stem, catalog-independent, ahead of the cwd-relative file of the same shape.
                // A stem no playbook holds falls through to the ordinary handling below.
                let playbook = if spill.is_none() && selector.as_ref().is_none_or(|s| !s.raw) {
                    self.schemes
                        .iter()
                        .find_map(|scheme| scheme.playbook_path(&file))
                } else {
                    None
                };
                if spill.is_none() && playbook.is_none() && !file.starts_with("file://") {
                    self.host
                        .check_read(&crate::env::SandboxPolicy(&self.sandbox), &file)?;
                }
                let special = if spill.is_none() && playbook.is_none() {
                    let gate = self.gate();
                    let target = file.clone();
                    let raw = selector.as_ref().is_some_and(|s| s.raw);
                    let (member_bytes, rows) =
                        (self.max_archive_member_bytes, self.sqlite_rows_max);
                    let task = tokio::task::spawn_blocking(move || {
                        read_formats::read_path(
                            &target,
                            raw,
                            &gate.cwd,
                            |path| gate.admit(path),
                            member_bytes,
                            rows,
                        )
                    });
                    self.join_read(task, cancel).await?
                } else {
                    None
                };
                let absolute = match (&spill, &special, &playbook) {
                    (Some(spill), _, _) => spill.clone(),
                    (_, Some((_, origin)), _) => origin.clone(),
                    (_, None, Some(playbook)) => playbook.clone(),
                    (None, None, None) => resolve_read_path(&file, self.host.cwd())
                        .with_context(|| format!("cannot resolve {file}"))?,
                };
                let sed_file =
                    if file.starts_with("file://") || spill.is_some() || playbook.is_some() {
                        absolute.display().to_string()
                    } else {
                        file.clone()
                    };
                let local = self.host.is_local();
                // A spill or playbook file is refused but not held to the read scope.
                let plain = spill.is_none() && playbook.is_none();
                if !local && !plain {
                    crate::env::refuse(self.index.as_ref(), &absolute)?;
                }
                // On this machine the check and the open are one blocking task, so no await
                // falls between them.
                let loaded = if local {
                    let gate = self.gate();
                    let target = absolute.clone();
                    let named = file.clone();
                    let generated = special.is_some();
                    let is_playbook = playbook.is_some();
                    let stream_spec = (selector.is_none() && !window.summary)
                        .then(|| (self.window_spec(window), self.snapshot_max_bytes));
                    let flags = [
                        (frank_fmt::text::FLAG_FACTORY, self.factory),
                        (frank_fmt::text::FLAG_PLAIN, !self.factory),
                        (frank_fmt::text::FLAG_RESEARCH_ONLINE, self.research_online),
                    ];
                    let task = tokio::task::spawn_blocking(move || {
                        if plain {
                            gate.admit(&target)
                                .with_context(|| format!("cannot read {named}"))?;
                        } else {
                            crate::env::refuse(gate.index.as_ref(), &target)?;
                        }
                        (!generated)
                            .then(|| {
                                if is_playbook {
                                    load::load_playbook(&target, stream_spec, &flags)
                                } else {
                                    load::load(&target, stream_spec)
                                }
                            })
                            .transpose()
                    });
                    self.join_read(task, cancel).await?
                } else {
                    None
                };
                let rendered_in_load = local && playbook.is_some();
                // A generated source (notebook, SQLite table, archive member) has no file to
                // point a snapshot at, so only a plain file carries an origin and a sed name.
                let (source, origin, sed_file) = match special {
                    Some((source, _)) => (source, None, None),
                    None => {
                        let bytes = match loaded {
                            Some(Loaded::Window(read)) => {
                                return self.streamed_entry(&read, &sed_file, window).await;
                            }
                            Some(Loaded::Bytes(bytes)) => bytes,
                            None => {
                                if selector.is_none()
                                    && !window.summary
                                    && playbook.is_none()
                                    && let Some(entry) =
                                        self.stream_window(&absolute, &sed_file, window).await?
                                {
                                    return Ok(entry);
                                }
                                self.host.host().read_file(&absolute).await?
                            }
                        };
                        if let Some(probe) = image::probe(&bytes) {
                            return self.image_entry(
                                path,
                                &absolute,
                                selector.as_ref(),
                                &bytes,
                                probe,
                            );
                        }
                        let source = String::from_utf8(bytes).with_context(|| {
                            format!("{} is not valid UTF-8 text", absolute.display())
                        })?;
                        let source = if playbook.is_some() && !rendered_in_load {
                            frank_fmt::text::render_blocks(
                                &source,
                                &[
                                    (frank_fmt::text::FLAG_FACTORY, self.factory),
                                    (frank_fmt::text::FLAG_PLAIN, !self.factory),
                                    (
                                        frank_fmt::text::FLAG_RESEARCH_ONLINE,
                                        self.research_online,
                                    ),
                                ],
                            )
                        } else {
                            source
                        };
                        (source, Some(absolute), Some(sed_file))
                    }
                };
                (source, selector, origin, sed_file)
            }
        };
        if selector.as_ref().is_some_and(|selector| selector.conflicts) {
            let Some(origin) = origin.as_deref() else {
                bail!("{path} is not a file, so it has no merge conflicts to list");
            };
            // The registered display path drops the `:conflicts` selector, so a receipt names the
            // file rather than the read that listed it.
            let display = match split_selector(path) {
                Ok((base, Some(_))) => base,
                _ => path.to_owned(),
            };
            return Ok(self.list_conflicts(origin, &display, &source));
        }
        let file_lines = source.split('\n').count();

        let (ranged, numbers) = select_lines(&source, selector.as_ref())?;
        if selector.as_ref().is_some_and(|selector| selector.raw) {
            let (text, shown) = raw_window(&ranged, window.offset, window.limit)?;
            if let Some(origin) = &origin {
                // Like a plain read, a store that cannot record does not fail the read.
                let _ = self
                    .snapshots
                    .record_read(origin, &source, &numbers[shown])
                    .await;
            }
            return Ok(Entry {
                text,
                details: None,
                image: None,
            });
        }

        let mut header = None;
        let mut parse_cache = None;
        let (ranged, numbers) =
            if window.summary {
                let folded = origin.as_deref().zip(self.summarizer.as_ref()).and_then(
                    |(path, summarizer)| {
                        summarizer.summarize(
                            path,
                            &ranged,
                            self.summary_body_lines,
                            self.summary_comment_lines,
                        )
                    },
                );
                match folded {
                    Some(summary) => {
                        header = Some(format!(
                            "[summary: {}, {} lines elided]",
                            summary.language, summary.elided
                        ));
                        parse_cache = Some((summary.cache_hits, summary.cache_parses));
                        (Cow::Owned(summary.lines.join("\n")), Vec::new())
                    }
                    None => {
                        header = Some(
                        "[summary: no language configured for this file, showing the whole text]"
                            .to_owned(),
                    );
                        (ranged, numbers)
                    }
                }
            } else {
                (ranged, numbers)
            };

        // `split('\n')` matches JavaScript's `split("\n")`: an empty file is one empty line.
        let all_lines: Vec<&str> = ranged.split('\n').collect();
        let start_line = window
            .offset
            .map_or(0, |offset| to_usize(offset.saturating_sub(1)));
        // A user limit is honored first; the truncation in `window_entry` then applies the configured limits.
        let end_line = window.limit.map_or(all_lines.len(), |limit| {
            start_line
                .saturating_add(to_usize(limit))
                .min(all_lines.len())
        });
        // Past the end of the text the window is empty, and `window_entry` names the offset.
        let window_lines = all_lines.get(start_line..end_line).unwrap_or_default();
        let window_numbers = numbers.get(start_line..end_line).unwrap_or_default();
        self.window_entry(WindowText {
            total_lines: all_lines.len(),
            file_lines,
            start_line,
            offset: window.offset,
            lines: window_lines,
            numbers: window_numbers,
            first_line_len: window_lines.first().map_or(0, |line| line.len()),
            has_limit: window.limit.is_some(),
            selector: selector.as_ref(),
            sed_file: sed_file.as_deref(),
            origin: origin.as_deref().map(|origin| (origin, source.as_str())),
            header,
            parse_cache,
        })
        .await
    }

    /// The lines a streamed read keeps.
    fn window_spec(&self, window: Window) -> LineWindowSpec {
        LineWindowSpec {
            skip: window
                .offset
                .map_or(0, |offset| to_usize(offset.saturating_sub(1))),
            // One line past the cut, so a trailing blank line is never the last kept line, which
            // split_lines_for_counting (crates/frank-fmt/src/format.rs) would drop and make the
            // window count one line short.
            keep: window.limit.map_or(self.limits.max_lines + 2, to_usize),
            max_bytes: self.limits.max_bytes,
            max_width: self.max_line_width,
        }
    }

    /// A windowed read of a plain file over `read.snapshotMaxBytes` on a guest host, with no
    /// selector and no `summary`; `load::load` is the local one. The window streams through the
    /// host, so memory holds the window, not the file. `None` sends the read to the whole-file path.
    async fn stream_window(
        &self,
        absolute: &Path,
        sed_file: &str,
        window: Window,
    ) -> Result<Option<Entry>> {
        let Some(stat) = self.host.host().stat(absolute).await? else {
            return Ok(None);
        };
        if to_usize(stat.len) <= self.snapshot_max_bytes {
            return Ok(None);
        }
        let spec = self.window_spec(window);
        let Some(read) = load::text_window(self.host.host().read_window(absolute, spec).await)
        else {
            return Ok(None);
        };
        self.streamed_entry(&read, sed_file, window).await.map(Some)
    }

    /// The entry a streamed window prints.
    async fn streamed_entry(
        &self,
        read: &LineWindow,
        sed_file: &str,
        window: Window,
    ) -> Result<Entry> {
        let lines: Vec<&str> = read.lines.iter().map(String::as_str).collect();
        self.window_entry(WindowText {
            total_lines: read.total_lines,
            file_lines: read.total_lines,
            start_line: self.window_spec(window).skip,
            offset: window.offset,
            lines: &lines,
            // No snapshot records a streamed text: it is over `snapshotMaxBytes`, as `record_read` refuses.
            numbers: &[],
            first_line_len: read.first_line_len,
            has_limit: window.limit.is_some(),
            selector: None,
            sed_file: Some(sed_file),
            origin: None,
            header: None,
            parse_cache: None,
        })
        .await
    }

    /// The text a read prints for one window: the notices that cut it, the details, and the
    /// snapshot tag. A whole-file read and a streamed read both print through here.
    async fn window_entry(&self, window: WindowText<'_>) -> Result<Entry> {
        if window.start_line >= window.total_lines {
            bail!(
                "Offset {} is beyond end of file ({} lines total)",
                window.offset.unwrap_or_default(),
                window.total_lines
            );
        }
        let summarized = window.header.is_some();
        let start_display = window.start_line + 1;
        let selected = join_cut(window.lines, self.max_line_width);
        let truncation = truncate_head(&selected, self.limits);
        let shown = if truncation.first_line_exceeds_limit {
            0
        } else if truncation.truncated {
            truncation.output_lines
        } else {
            window.lines.len()
        };
        // The snapshot store is an aid to restore and to the anchored guard, so a store that
        // cannot record does not fail the read: the read prints no header instead. A summary's
        // folded lines do not map one-to-one to the source, so it records no lines.
        let tag_line = match window.origin {
            Some((origin, source)) => {
                let seen: Vec<usize> = if summarized {
                    Vec::new()
                } else {
                    // A line the width cut shortened was not shown whole, so an anchored edit must not name it.
                    window.numbers[..shown]
                        .iter()
                        .zip(window.lines)
                        .filter(|(_, line)| {
                            self.max_line_width == 0 || fits(line, self.max_line_width)
                        })
                        .map(|(number, _)| *number)
                        .collect()
                };
                self.snapshots
                    .record_read(origin, source, &seen)
                    .await
                    .ok()
                    .flatten()
                    .map(|tag| format!("[{}#{tag}]", display_path(self.host.cwd(), origin)))
            }
            None => None,
        };

        let (text, mut details) = if truncation.first_line_exceeds_limit {
            let sed_n = sed_line(window.selector, window.start_line, window.file_lines);
            let size = format_size(window.first_line_len);
            let limit = format_size(self.limits.max_bytes);
            let text = match window.sed_file {
                Some(sed_file) => format!(
                    "[Line {sed_n} is {size}, exceeds {limit} limit. Use bash: sed -n '{sed_n}p' {sed_file} | head -c {}]",
                    self.limits.max_bytes,
                ),
                None => format!(
                    "[Line {sed_n} is {size}, exceeds {limit} limit. Use offset={sed_n} to read it in pieces.]"
                ),
            };
            (text, Some(truncation_details(&truncation)))
        } else if truncation.truncated {
            (
                format!(
                    "{}\n\n{}",
                    truncation.content,
                    continuation_notice(
                        start_display,
                        &truncation,
                        window.total_lines,
                        self.limits
                    )
                ),
                Some(truncation_details(&truncation)),
            )
        } else {
            let end_line = window.start_line + window.lines.len();
            let text = if window.has_limit && end_line < window.total_lines {
                format!(
                    "{}\n\n[{} more lines in file. Use offset={} to continue.]",
                    truncation.content,
                    window.total_lines - end_line,
                    end_line + 1,
                )
            } else {
                truncation.content
            };
            (text, None)
        };

        // The folded lines' parse-cache counters, when a summarizer folded the text.
        if let Some((hits, parses)) = window.parse_cache {
            let object = details.get_or_insert_with(|| json!({}));
            object["parseCacheHits"] = json!(hits);
            object["parseCacheParses"] = json!(parses);
        }
        // The card numbers the rows it draws from this line. A summary folds lines and an
        // over-long first line prints a notice, so neither rows map to file lines.
        if !summarized && !truncation.first_line_exceeds_limit {
            details.get_or_insert_with(|| json!({}))["startLine"] = json!(start_display);
        }
        let text = match window.header {
            Some(header) => format!("{header}\n{text}"),
            None => text,
        };
        // The header carries the tag of the text this read showed, so an anchored edit can name
        // the exact version it is editing. A summary shows folded lines, so it prints no header.
        let text = match tag_line.filter(|_| !summarized) {
            Some(tag_line) => format!("{tag_line}\n{text}"),
            None => text,
        };
        Ok(Entry {
            text,
            details,
            image: None,
        })
    }

    /// `read conflict://<N>` (optionally `/ours`, `/theirs`, `/base`): the recorded block, or one
    /// side of it, as plain lines, cut by the same limits and continuation notice a plain read
    /// uses. `offset` and `limit` count the file's own line numbers, which the block's lines carry.
    fn read_conflict(&self, target: conflict::Target, window: Window) -> Result<Entry> {
        let Some(id) = target.id else {
            bail!(
                "reading `conflict://*` is not supported: the wildcard is write-only. Use `read <path>:conflicts` for the list, or `read conflict://<N>` for one block"
            );
        };
        let block = self.conflicts.get(id).ok_or_else(|| {
            anyhow!(
                "conflict #{id} is not registered in this session: `read <path>:conflicts` registers a file's blocks and prints their ids"
            )
        })?;
        let (lines, first_line) = conflict::render(&block, target.scope)?;
        let total_lines = lines.len();
        let start_line = window
            .offset
            .map_or(0, |offset| to_usize(offset).saturating_sub(first_line));
        if start_line >= total_lines {
            bail!(
                "Offset {} is beyond end of conflict #{id} ({} lines from file line {first_line})",
                window.offset.unwrap_or_default(),
                total_lines
            );
        }
        let end_line = match window.limit {
            Some(limit) => start_line.saturating_add(to_usize(limit)).min(total_lines),
            None => total_lines,
        };
        let window_lines: Vec<&str> = lines[start_line..end_line]
            .iter()
            .map(String::as_str)
            .collect();
        let selected = join_cut(&window_lines, self.max_line_width);
        let truncation = truncate_head(&selected, self.limits);
        let start_display = first_line + start_line;
        let mut details = json!({
            "conflictId": id,
            "path": block.display,
            "startLine": first_line,
        });
        let text = if truncation.first_line_exceeds_limit {
            details["truncation"] = truncation_details(&truncation);
            let size = format_size(lines[start_line].len());
            let limit = format_size(self.limits.max_bytes);
            format!(
                "[Line {start_display} is {size}, exceeds {limit} limit. Use bash: sed -n '{start_display}p' {} | head -c {}]",
                block.display, self.limits.max_bytes
            )
        } else if truncation.truncated {
            details["truncation"] = truncation_details(&truncation);
            let notice = continuation_notice(
                start_display,
                &truncation,
                first_line + total_lines - 1,
                self.limits,
            );
            format!("{}\n\n{notice}", truncation.content)
        } else if end_line < total_lines {
            let remaining = total_lines - end_line;
            let next_offset = first_line + end_line;
            format!(
                "{}\n\n[{remaining} more lines in the block. Use offset={next_offset} to continue.]",
                truncation.content
            )
        } else {
            truncation.content
        };
        Ok(Entry {
            text,
            details: Some(details),
            image: None,
        })
    }

    /// `<path>:conflicts`: register every complete block in the file and name its id. Ids stay
    /// valid until the block is resolved, so resolving one never renumbers the rest.
    fn list_conflicts(&self, origin: &Path, display: &str, source: &str) -> Entry {
        let ids = self.conflicts.register(origin, display, source);
        if ids.is_empty() {
            return Entry {
                text: format!("No unresolved git merge conflicts in {display}."),
                details: Some(json!({"conflictCount": 0})),
                image: None,
            };
        }
        let mut text = format!(
            "{} unresolved conflict block(s) in {display}, each under the id shown:",
            ids.len()
        );
        for id in &ids {
            if let Some(block) = self.conflicts.get(*id) {
                let (start, end) = (block.start + 1, block.end + 1);
                let base = block
                    .base
                    .map(|base| format!(", base at L{}", base + 1))
                    .unwrap_or_default();
                text.push_str(&format!("\n#{id} L{start}-L{end}{base}"));
            }
        }
        text.push_str(
            "\nRead one with `conflict://<N>` (`/ours`, `/theirs` or `/base` shows one side). Resolve it with `write({ path: \"conflict://<N>\", content })`, where a line that is exactly `@ours`, `@theirs`, `@base` or `@both` expands to that side; `conflict://*` resolves every registered block in one call.",
        );
        Entry {
            text,
            details: Some(json!({"conflictCount": ids.len(), "conflictIds": ids})),
            image: None,
        }
    }
}

impl AgentTool for ReadTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        if let Some(url) = args
            .get("path")
            .and_then(Value::as_str)
            .and_then(addr::url_of)
        {
            return self.fetch(url, call_id, cancel, on_update);
        }
        Box::pin(async move {
            // A read past `bash.asyncThresholdSecs` moves to a job, as a bash command does, so a
            // slow file never holds the agent's turn. The job outlives this call: its result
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
                        move |job| Box::pin(async move { tool.read_file(&args, &job).await }),
                    )
                    .await;
            }
            self.read_file(args, cancel).await
        })
    }
}

/// The offset, limit and summary flag one call applies to every path it names.
#[derive(Clone, Copy)]
struct Window {
    offset: Option<u64>,
    limit: Option<u64>,
    summary: bool,
}

/// The window a read prints, as `ReadTool::window_entry` takes it. The lines are either the whole
/// text's or, for a streamed read, the kept window alone.
struct WindowText<'a> {
    /// Lines in the text the window came from: the file, or the summary that folds it.
    total_lines: usize,
    /// Lines in the file itself, which a `sed -n` recovery counts.
    file_lines: usize,
    /// 0-based index of the window's first line.
    start_line: usize,
    /// The offset the call gave, for the out-of-range error.
    offset: Option<u64>,
    lines: &'a [&'a str],
    /// The file line of each window line. Empty when nothing records them.
    numbers: &'a [usize],
    /// The true byte length of the window's first line.
    first_line_len: usize,
    /// Whether the call set a `limit`, so the lines after the window get a notice.
    has_limit: bool,
    selector: Option<&'a Selector>,
    /// The path a `sed -n` recovery names, when the text is a plain file.
    sed_file: Option<&'a str>,
    /// The file a snapshot records, and the text it records.
    origin: Option<(&'a Path, &'a str)>,
    /// The `[summary: ...]` line of a summarized read.
    header: Option<String>,
    /// The parse-cache hits and parses a summarizer reported for its fold.
    parse_cache: Option<(u64, u64)>,
}

/// One path's output: the text it prints, the details that go with it, and the image block a
/// read of an image file attaches beside the text.
struct Entry {
    text: String,
    details: Option<Value>,
    image: Option<ImageContent>,
}

/// A path as the hashline header shows it: relative to the working directory when it is under it.
/// `at`, moved to the end of the UTF-8 character that straddles it. Bytes that are no character
/// leave `at` where it is, and the page shows them lossily.
fn char_edge(bytes: &[u8], at: usize) -> usize {
    let at = at.min(bytes.len());
    let Some(start) = (at.saturating_sub(3)..at)
        .rev()
        .find(|&index| bytes[index] & 0xC0 != 0x80)
    else {
        return at;
    };
    let end = start + bytes[start].leading_ones() as usize;
    match bytes.get(start..end) {
        Some(character) if end > at && std::str::from_utf8(character).is_ok() => end,
        _ => at,
    }
}

fn display_path(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

impl ReadTool {
    /// `read` on an http(s) URL goes through webfetch, so the URL's fetch policy is webfetch's.
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        call_id: &'a str,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        let Some(reader) = self.url_reader.as_ref() else {
            return Box::pin(ready(Err::<AgentToolResult, anyhow::Error>(anyhow!(
                "read does not fetch URLs; call webfetch with {{\"url\": \"{url}\"}}"
            ))));
        };
        Box::pin(async move {
            let args: JsonObject = serde_json::from_value(json!({ "url": url }))?;
            reader.execute(call_id, &args, cancel, on_update).await
        })
    }
}

fn definition(limits: ToolLimits, max_line_width: usize) -> Tool {
    let width = if max_line_width == 0 {
        "Lines are not cut".to_owned()
    } else {
        format!(
            "Lines over {max_line_width} characters (ANSI escapes count zero) are cut with `…`"
        )
    };
    Tool {
        name: "read".to_owned(),
        description: format!(
            "Read a text file or image (`png`, `jpg`, `gif`, `webp`). Text stops at {} lines or {}. {width}. Page large files with offset/limit; continue until complete. Several files: `;`- or space-separated. One image per call, attached scaled to `read.maxImageDimension`; text-only models get a note.",
            limits.max_lines,
            format_size(limits.max_bytes),
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Selectors and addresses: `docs://docs/tools.md#read`.",
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "1-based",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                },
                "summary": {
                    "type": "boolean",
                    "description": "Fold long bodies and comments; other files come back whole.",
                },
                "page": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("1-based page of a `frank-result-<hex>` spill, {RESULT_PAGE_BYTES} bytes each."),
                },
            },
            "required": ["path"],
        }),
    }
}

/// The notice a read prints when a limit cut it: the lines it showed, the last line number of the
/// text it was showing, and the offset that continues from the cut. A rendered conflict block
/// numbers its lines with the file's own, so both reads share this.
fn continuation_notice(
    start_display: usize,
    truncation: &TruncationResult,
    last_line: usize,
    limits: ToolLimits,
) -> String {
    let end_display = start_display + truncation.output_lines - 1;
    let range = format!("Showing lines {start_display}-{end_display} of {last_line}");
    let next_offset = end_display + 1;
    match truncation.truncated_by {
        Some(TruncatedBy::Bytes) => format!(
            "[{range} ({} limit). Use offset={next_offset} to continue.]",
            format_size(limits.max_bytes),
        ),
        Some(TruncatedBy::Lines) | None => {
            format!("[{range}. Use offset={next_offset} to continue.]")
        }
    }
}

/// The `details` pi attaches when output was truncated: `{ truncation: TruncationResult }`, with
/// pi's field names.
fn truncation_details(truncation: &TruncationResult) -> Value {
    let truncated_by = match truncation.truncated_by {
        None => Value::Null,
        Some(TruncatedBy::Lines) => json!("lines"),
        Some(TruncatedBy::Bytes) => json!("bytes"),
    };
    json!({
        "truncation": {
            "content": truncation.content,
            "truncated": truncation.truncated,
            "truncatedBy": truncated_by,
            "totalLines": truncation.total_lines,
            "totalBytes": truncation.total_bytes,
            "outputLines": truncation.output_lines,
            "outputBytes": truncation.output_bytes,
            "lastLinePartial": truncation.last_line_partial,
            "firstLineExceedsLimit": truncation.first_line_exceeds_limit,
            "maxLines": truncation.max_lines,
            "maxBytes": truncation.max_bytes,
        },
    })
}

fn optional_u64(args: &JsonObject, key: &str) -> Result<Option<u64>> {
    args.get(key)
        .map(|value| {
            value
                .as_u64()
                .with_context(|| format!("`{key}` must be a non-negative integer"))
        })
        .transpose()
}

fn optional_bool(args: &JsonObject, key: &str) -> Result<bool> {
    Ok(args
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .with_context(|| format!("`{key}` must be a boolean"))
        })
        .transpose()?
        .unwrap_or(false))
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Lines joined with `\n`, each cut to `width` visible cells. Width 0 keeps every line whole.
fn join_cut(lines: &[&str], width: usize) -> String {
    if width == 0 {
        return lines.join("\n");
    }
    let mut out = String::with_capacity(lines.iter().map(|line| line.len() + 1).sum());
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&truncate_visible(line, width));
    }
    out
}
