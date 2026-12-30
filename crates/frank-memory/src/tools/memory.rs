//! The `memory` tool. Donor: old Frank b134a953 `crates/frank_memory/src/tool.rs`.

use std::future::ready;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::memory::import::take_in_old_lessons;
use crate::memory::{Kind, MemoryEntry, MemoryStore, Saved, dir, project_name};
use frank_settings::memory::MemorySettings;
use frank_tool_api::output::text_result;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("memory");

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn entry<C: AsRef<MemorySettings>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<MemorySettings>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(MemoryTool::new(env.agent_dir, env.config.as_ref(), env.cwd)?),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str =
    "Remember facts across sessions, recall them by keyword, and update or forget them by id";

pub struct MemoryTool {
    agent_dir: PathBuf,
    store: MemoryStore,
    project: Option<String>,

    recall_limit: usize,
    resume_entries: usize,
    dedupe_overlap: f32,
    definition: Tool,
}

impl MemoryTool {
    pub fn new(agent_dir: &Path, settings: &MemorySettings, cwd: &Path) -> Result<Self> {
        let dir = dir(agent_dir, settings)?;
        Ok(Self {
            agent_dir: agent_dir.to_path_buf(),
            store: MemoryStore::new(&dir),
            project: project_name(cwd),
            recall_limit: settings.recall_limit,
            resume_entries: settings.resume_entries,
            dedupe_overlap: settings.dedupe_overlap,
            definition: definition(settings.recall_limit, settings.resume_entries),
        })
    }

    fn run(&self, args: &JsonObject) -> Result<String> {
        take_in_old_lessons(&self.agent_dir, &self.store)?;
        match serde_json::from_value::<MemoryCall>(serde_json::Value::Object(args.clone()))? {
            MemoryCall::Remember {
                text,
                context,
                kind,
                items,
            } => match (text, items.is_empty()) {
                (Some(text), true) => {
                    self.remember_one(kind, &with_context(&text, context.as_deref()))
                }
                (None, false) => self.remember_batch(&items),
                _ => bail!("remember takes either text or a non-empty items list, not both"),
            },
            MemoryCall::Recall { keyword, limit } => {
                let limit = limit.map_or(self.recall_limit, NonZeroUsize::get);
                let entries = self.store.recall(&keyword, limit)?;
                if entries.is_empty() {
                    return Ok("No relevant memories found.".to_owned());
                }
                Ok(render_with_ids(&entries))
            }
            MemoryCall::Resume { limit } => {
                let limit = limit.map_or(self.resume_entries, NonZeroUsize::get);
                Ok(render_numbered(&self.store.recall("", limit)?))
            }
            MemoryCall::Update { id, text } => {
                if self.store.edit(&id, Some(&text), false)? {
                    Ok(format!("Memory {id} updated."))
                } else {
                    Ok(format!("Memory {id} was not found."))
                }
            }
            MemoryCall::Forget { id } => {
                if self.store.edit(&id, None, true)? {
                    Ok(format!("Memory {id} deleted."))
                } else {
                    Ok(format!("Memory {id} was not found."))
                }
            }
        }
    }

    fn remember_one(&self, kind: Kind, text: &str) -> Result<String> {
        let (entry, saved) = self.store.remember(
            kind,
            text,
            self.project.as_deref(),
            self.dedupe_overlap,
            &[],
        )?;
        Ok(match saved {
            Saved::Added => format!(
                "Remembered {}: {} (id: {})",
                entry.kind.as_str(),
                entry.text,
                entry.id
            ),
            Saved::MergedExisting | Saved::Unchanged => format!(
                "Updated note {} (the store already held this or a near-identical note): {}: {}",
                entry.id,
                entry.kind.as_str(),
                entry.text
            ),
        })
    }

    /// Saves each item as a fact. The ids saved so far go in `keep`, so an item cannot overwrite
    /// one saved earlier in the same batch.
    fn remember_batch(&self, items: &[BatchItem]) -> Result<String> {
        let mut saved_ids: Vec<String> = Vec::with_capacity(items.len());
        let mut lines = Vec::with_capacity(items.len() + 1);
        let (mut added, mut updated, mut unchanged) = (0usize, 0usize, 0usize);
        for item in items {
            let text = with_context(&item.text, item.context.as_deref());
            let (entry, saved) = self.store.remember(
                Kind::Fact,
                &text,
                self.project.as_deref(),
                self.dedupe_overlap,
                &saved_ids,
            )?;
            match saved {
                Saved::Added => added += 1,
                Saved::MergedExisting => updated += 1,
                Saved::Unchanged => unchanged += 1,
            }
            lines.push(format!("- {} (id: {})", entry.text, entry.id));
            saved_ids.push(entry.id);
        }
        let mut header = format!("Memories: {added} added, {updated} updated");
        if unchanged > 0 {
            header.push_str(&format!(", {unchanged} already stored"));
        }
        header.push('.');
        lines.insert(0, header);
        Ok(lines.join("\n"))
    }
}

/// The note text: `text`, then `Context: <context>` on its own line when the context is not blank.
fn with_context(text: &str, context: Option<&str>) -> String {
    match context.filter(|context| !context.trim().is_empty()) {
        Some(context) => format!("{text}\nContext: {context}"),
        None => text.to_owned(),
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum MemoryCall {
    Remember {
        text: Option<String>,
        context: Option<String>,
        #[serde(default)]
        kind: Kind,
        #[serde(default)]
        items: Vec<BatchItem>,
    },
    Recall {
        #[serde(default)]
        keyword: String,
        limit: Option<NonZeroUsize>,
    },
    Resume {
        limit: Option<NonZeroUsize>,
    },
    Update {
        id: String,
        text: String,
    },
    Forget {
        id: String,
    },
}

#[derive(Deserialize)]
struct BatchItem {
    text: String,
    context: Option<String>,
}

impl AgentTool for MemoryTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(ready(self.run(args).map(text_result)))
    }
}

fn definition(recall_limit: usize, resume_entries: usize) -> Tool {
    let kinds: Vec<&str> = Kind::ALL.iter().map(|k| k.as_str()).collect();
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Keep notes that outlive this session. `remember` saves `text` with an optional `context` under a `kind` (default fact), or a batch of `items`; a save near-identical to an existing note updates that note in place. `recall` lists notes whose text contains `keyword`, ignoring case, newest first, up to `limit` (default {recall_limit}). `resume` lists the newest notes numbered, up to `limit` (default {resume_entries}). `update` changes the note `id` to `text`; `forget` deletes the note `id`. Each line names its note's id."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["remember", "recall", "resume", "update", "forget"], "description": "Operation to run."},
                "text": {"type": "string", "description": "remember: what to keep. update: the new text."},
                "context": {"type": "string", "description": "remember: where the note applies; optional."},
                "kind": {"type": "string", "enum": kinds, "description": "remember: default fact."},
                "items": {"type": "array", "minItems": 1, "description": "remember: notes to save in one call, instead of `text`.", "items": {"type": "object", "properties": {"text": {"type": "string"}, "context": {"type": "string"}}, "required": ["text"]}},
                "keyword": {"type": "string", "description": "recall: text to look for, ignoring case."},
                "limit": {"type": "integer", "minimum": 1, "description": "recall, resume: most entries returned."},
                "id": {"type": "string", "description": "update, forget: the id a line shows."},
            },
            "required": ["op"],
        }),
    }
}

/// One `kind: text` line per entry, newest first. No matches return an empty string.
pub fn render(entries: &[MemoryEntry]) -> String {
    entries
        .iter()
        .map(entry_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `render` with each line ending in the entry's id, for `recall`.
fn render_with_ids(entries: &[MemoryEntry]) -> String {
    entries
        .iter()
        .map(with_id)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `render_with_ids` with each line numbered from 1, for `resume`.
fn render_numbered(entries: &[MemoryEntry]) -> String {
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| format!("{}. {}", i + 1, with_id(entry)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn entry_line(entry: &MemoryEntry) -> String {
    format!("{}: {}", entry.kind.as_str(), entry.text)
}

fn with_id(entry: &MemoryEntry) -> String {
    format!("{} (id: {})", entry_line(entry), entry.id)
}
