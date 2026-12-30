//! The `ls` tool: directory entries, sorted, with `/` on directories. Port of pi's
//! `core/tools/ls.ts` at a pinned commit. Cut: pluggable operations (no remote caller in M1; the
//! runtime passes `cwd` and the tool reads the local filesystem).

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use icu_collator::options::CollatorOptions;
use icu_collator::{CollatorBorrowed, CollatorPreferences};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use frank_machine::host::bash_config::BashConfig;
use frank_sandbox::Sandbox;
use frank_tool_api::output::{Notices, text_result};
use frank_tool_api::spill::{Spill, SpillConfig};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::format_size;
use frank_fs::path_utils::resolve_to_cwd;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("ls");

use crate::env::{Entry, Env};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

const LS_SNIPPET: &str = "List directory contents";

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: true,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(LsTool::new(
            env.cwd,
            env.limits,
            &env.config.bash,
            env.scratch_dir,
            env.text.common.aborted.clone(),
            env.sandbox,
        )),
        prompt_snippet: Some(LS_SNIPPET),
    }))
}

#[derive(Clone)]
pub struct LsTool {
    cwd: PathBuf,
    limits: ToolLimits,
    spill: Spill,
    /// Built once: the description carries the configured limits, and `definition` returns a
    /// reference.
    definition: Tool,
    /// The text a cancelled listing fails with, from the text table.
    aborted: String,
    /// Refuses a relative path that escapes the working directory.
    sandbox: Sandbox,
}

impl LsTool {
    pub fn new(
        cwd: &Path,
        limits: ToolLimits,
        bash: &BashConfig,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
    ) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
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
            limits,
            definition: definition(limits),
            aborted,
            sandbox: sandbox.clone(),
        }
    }

    fn list_dir(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        if let Some(path) = args.get("path").and_then(Value::as_str) {
            self.sandbox.check(path)?;
        }
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let limit = match args.get("limit").and_then(Value::as_f64) {
            None => self.limits.ls_limit,
            Some(n) if n.fract() == 0.0 && n >= 1.0 => n as usize,
            Some(n) => bail!("limit must be a whole number of at least 1, got {n}"),
        };

        let dir = resolve_to_cwd(path, &self.cwd)?;
        if !dir.exists() {
            bail!("Path not found: {}", dir.display());
        }
        if !dir.is_dir() {
            bail!("Not a directory: {}", dir.display());
        }

        let entries: Vec<String> = std::fs::read_dir(&dir)
            .and_then(|entries| {
                entries
                    .map(|entry| {
                        entry.map(|entry| entry.file_name().to_string_lossy().into_owned())
                    })
                    .collect()
            })
            .map_err(|error| anyhow!("Cannot read directory: {}: {error}", dir.display()))?;
        let mut sorted = SortedNames::new(entries)?;

        let mut results: Vec<String> = Vec::new();
        let mut entry_limit_reached = false;
        while let Some(entry) = sorted.next_name() {
            if cancel.is_cancelled() {
                bail!(self.aborted.clone());
            }
            if results.len() >= limit {
                entry_limit_reached = true;
                break;
            }
            // `metadata` follows symlinks: a link to a directory is listed as one. An entry whose
            // target cannot be read (a broken link) is still listed, by its plain name.
            if std::fs::metadata(dir.join(&entry)).is_ok_and(|metadata| metadata.is_dir()) {
                results.push(format!("{entry}/"));
            } else {
                results.push(entry);
            }
        }

        if results.is_empty() {
            return Ok(text_result("(empty directory)".to_owned()));
        }

        let mut notices = Notices::default();
        if entry_limit_reached {
            notices.add(
                format!(
                    "{limit} entries limit reached. Use limit={} for more",
                    limit.saturating_mul(self.limits.limit_hint_multiplier)
                ),
                "entryLimitReached",
                json!(limit),
            );
        }
        let output = notices.truncate_bytes(&results.join("\n"), self.limits, &self.spill);
        Ok(notices.into_result(output))
    }
}

impl LsTool {
    /// The listing walks the directory and stats each entry, so it runs on a blocking thread: on
    /// the daemon's one runtime thread it would stall every session. The thread stops itself on the
    /// same token. A result that is already in hand wins over a cancel that arrives in the same poll.
    async fn list_async(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let tool = self.clone();
        let args = args.clone();
        let worker_cancel = cancel.clone();
        let handle = tokio::task::spawn_blocking(move || tool.list_dir(&args, &worker_cancel));
        tokio::pin!(handle);
        tokio::select! {
            biased;
            joined = &mut handle => {
                Ok(joined.map_err(|error| anyhow!("ls listing failed: {error}"))??)
            }
            () = cancel.cancelled() => {
                if let Some(joined) = futures_util::future::FutureExt::now_or_never(&mut handle) {
                    return joined.map_err(|error| anyhow!("ls listing failed: {error}"))?;
                }
                bail!(self.aborted.clone())
            }
        }
    }
}

impl AgentTool for LsTool {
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
        Box::pin(self.list_async(args, cancel))
    }
}

/// Sorts entry names the way pi's `ls` does: by the lowercased name under ICU root collation, then
/// by the original name's byte order.
/// Sorts entry names the way pi's `ls` does: by the lowercased name under ICU root collation, then
/// by the original name's byte order. Yields them a prefix at a time. A listing stops at its limit, so
/// sorting the whole directory wastes most of its collator compares: the next chunk is partitioned
/// out of the rest and only that chunk is sorted. Names are unique, so the order is total and the
/// yielded sequence equals a full sort.
struct SortedNames {
    collator: CollatorBorrowed<'static>,
    keyed: Vec<(String, String)>,
    /// Positions `..sorted_upto` hold the smallest names, in order.
    sorted_upto: usize,
    next: usize,
}

impl SortedNames {
    fn new(names: Vec<String>) -> Result<Self> {
        let collator =
            CollatorBorrowed::try_new(CollatorPreferences::default(), CollatorOptions::default())
                .map_err(|error| anyhow!("collation data unavailable: {error}"))?;
        // Root collation. pi calls `localeCompare` with no locale, so Node uses the process default locale (en-NZ on the measured machine); root matched it on the 40-name fixture.
        let keyed: Vec<(String, String)> = names
            .into_iter()
            .map(|name| (name.to_lowercase(), name))
            .collect();
        Ok(Self {
            collator,
            keyed,
            sorted_upto: 0,
            next: 0,
        })
    }

    fn next_name(&mut self) -> Option<String> {
        if self.next == self.keyed.len() {
            return None;
        }
        if self.next == self.sorted_upto {
            // Chunks double, so a listing that reads k names does O(k log k) compares; the first is 32.
            let remaining = self.keyed.len() - self.sorted_upto;
            let take = remaining.min(self.sorted_upto.max(32));
            let end = self.sorted_upto + take;
            let collator = &self.collator;
            let cmp = |a: &(String, String), b: &(String, String)| {
                // Names equal after lowercasing keep byte order. Node leaves them in readdir order, which was byte order on the measured APFS volume.
                collator.compare(&a.0, &b.0).then_with(|| a.1.cmp(&b.1))
            };
            let rest = &mut self.keyed[self.sorted_upto..];
            if take < remaining {
                rest.select_nth_unstable_by(take - 1, cmp);
            }
            self.keyed[self.sorted_upto..end].sort_by(cmp);
            self.sorted_upto = end;
        }
        let name = std::mem::take(&mut self.keyed[self.next].1);
        self.next += 1;
        Some(name)
    }
}

fn definition(limits: ToolLimits) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "List a directory: sorted, `/` marks directories, dotfiles included. At most {} entries (`limit`) or {}.",
            limits.ls_limit,
            format_size(limits.max_bytes),
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Default the working directory",
                },
                "limit": {
                    "type": "number",
                },
            },
        }),
    }
}
