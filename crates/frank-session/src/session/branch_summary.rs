//! `/tree` branch summaries. When `/tree` moves the leaf off a branch that has messages, the
//! summary of that branch is written as a `branch_summary` entry at the new position, and
//! `store::context_messages` carries it into the next prompt as a user message.
//!
//! Source: pi `packages/coding-agent/src/core/compaction/branch-summarization.ts` at 746d995
//! (`collectEntriesForBranchSummary`, `prepareBranchEntries`, `generateBranchSummary`). The prompts
//! are pi's and live in `assets/prompts/branch_summary/`. The model request is
//! `compaction::complete`, shared with the compaction summaries.

use std::borrow::Cow;
use std::collections::HashSet;

use anyhow::Result;
use frank_types::Message;

use super::compaction::{self, CompactionDetails, FileOps};
use super::entries::SessionEntry;
use super::store::{SessionManager, context_messages};
use frank_config::app::CompactionLimits;

const PREAMBLE: &str = include_str!("../../../../assets/prompts/branch_summary/preamble.md");
const PROMPT: &str = include_str!("../../../../assets/prompts/branch_summary/prompt.md");
const FOCUS_PROMPT: &str = include_str!("../../../../assets/prompts/branch_summary/focus.md");

/// The default prompt suffix `prepare` appends before any focus instructions.
pub fn baked_prompt() -> &'static str {
    PROMPT
}

/// The summary text when the abandoned branch has no content left to send. Pi `generateBranchSummary`.
pub const NO_CONTENT: &str = "No content to summarize";

/// A summary entry still fits when the messages kept before it are under this permille of the
/// budget. Pi `prepareBranchEntries` (branch-summarization.ts:233) uses 0.9.
const SUMMARY_FIT_PERMILLE: u64 = 900;

/// The token budget the abandoned branch's messages must fit. It is the context window less the
/// reserve kept for the reply. Zero is no limit: when the reserve is zero or the window is unknown.
pub fn token_budget(context_window: Option<u64>, reserve_tokens: u64) -> u64 {
    match context_window {
        Some(window) if reserve_tokens > 0 => window.saturating_sub(reserve_tokens),
        _ => 0,
    }
}

/// The entries a `/tree` move leaves behind: the path from `old_leaf` up to, not including, its
/// deepest ancestor shared with `target`. `None` for either end is the root. Pi
/// `collectEntriesForBranchSummary` (branch-summarization.ts:108-146).
pub fn abandoned<'a>(
    session: &'a SessionManager,
    old_leaf: Option<&str>,
    target: Option<&str>,
) -> Result<Vec<Cow<'a, SessionEntry>>> {
    let Some(old_leaf) = old_leaf else {
        return Ok(Vec::new());
    };
    let old_path = session.get_branch(Some(old_leaf))?;
    let on_old_path: HashSet<&str> = old_path.iter().map(|entry| entry.id()).collect();
    let common = target
        .map(|id| session.get_branch(Some(id)))
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .rev()
        .find(|entry| on_old_path.contains(entry.id()))
        .map(|entry| entry.id().to_owned());
    let mut entries: Vec<Cow<'a, SessionEntry>> = old_path
        .into_iter()
        .rev()
        .take_while(|entry| Some(entry.id()) != common.as_deref())
        .collect();
    entries.reverse();
    Ok(entries)
}

/// Whether any of the entries reaches the model as a message: the case `/tree` offers a summary for.
pub fn has_messages(entries: &[Cow<'_, SessionEntry>], bash_run_cap: Option<usize>) -> bool {
    entries
        .iter()
        .any(|entry| !context_messages(entry, 0, bash_run_cap).is_empty())
}

/// The prompt for a summary request, and the file operations the summarised messages touched.
pub struct Prepared {
    pub prompt: String,
    pub file_ops: FileOps,
}

/// Collect file operations from messages that passed budget admission and are kept.
fn kept_branch_operations(messages: &[Message], file_ops: &mut FileOps) {
    compaction::extract_file_ops(messages, file_ops);
}

/// Pi `prepareBranchEntries` (branch-summarization.ts:193-247) and the prompt of
/// `generateBranchSummary`. Walks the entries newest first, keeping messages until `budget` is spent
/// (zero is no limit). A compaction or branch summary that overflows is kept when the rest is nearly
/// the whole budget. `None` when no message reaches the model.
pub fn prepare(
    entries: &[Cow<'_, SessionEntry>],
    budget: u64,
    instructions: Option<&str>,
    lim: &CompactionLimits,
    bash_run_cap: Option<usize>,
) -> Option<Prepared> {
    let mut file_ops = FileOps::default();
    for entry in entries {
        if let SessionEntry::BranchSummary(summary) = &**entry {
            compaction::fold_details(&mut file_ops, summary.details.as_ref());
        }
    }
    let mut kept: Vec<Vec<Message>> = Vec::new();
    let mut total = 0;
    for entry in entries.iter().rev() {
        let messages = context_messages(entry, 0, bash_run_cap);
        if messages.is_empty() {
            continue;
        }
        let tokens: u64 = messages
            .iter()
            .map(|message| compaction::estimate_tokens(message, lim))
            .sum();
        if budget > 0 && total + tokens > budget {
            let is_summary = matches!(
                &**entry,
                SessionEntry::Compaction(_) | SessionEntry::BranchSummary(_)
            );
            if is_summary
                && total.saturating_mul(1000) < budget.saturating_mul(SUMMARY_FIT_PERMILLE)
            {
                kept.push(messages);
            }
            break;
        }
        total += tokens;
        kept.push(messages);
    }
    let messages: Vec<Message> = kept.into_iter().rev().flatten().collect();
    if messages.is_empty() {
        return None;
    }
    // The walk above is newest first; the recency of a file use is its place in time, so the uses are
    // recorded from the oldest message on.
    kept_branch_operations(&messages, &mut file_ops);
    let conversation = compaction::serialize_conversation(&messages, lim);
    let focus = instructions
        .map(|text| format!("\n\n{}", FOCUS_PROMPT.replace("{instructions}", text)))
        .unwrap_or_default();
    Some(Prepared {
        prompt: format!("<conversation>\n{conversation}\n</conversation>\n\n{PROMPT}{focus}"),
        file_ops,
    })
}

/// The stored summary, which is pi's preamble, the model's text, then the file lists, and the
/// `details` that keep those file lists for later summaries. Pi `generateBranchSummary`
/// (branch-summarization.ts:367-377).
pub fn finish(text: &str, file_ops: &FileOps) -> (String, CompactionDetails) {
    let lists = compaction::file_lists(file_ops);
    let summary = format!(
        "{PREAMBLE}{text}{}",
        compaction::format_file_operations(&lists)
    );
    (
        summary,
        CompactionDetails {
            read_files: lists.read,
            modified_files: lists.modified,
            ..CompactionDetails::default()
        },
    )
}
