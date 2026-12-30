//! Tool-result pruning: shortens old tool results in the live transcript, before an automatic
//! compaction and after a compaction rebuild. `cut_for_overflow` is the harder cut for a turn that a
//! compaction could not bring under the model's window.
//!
//! The superseded and uneventful rules port the ideas of oh-my-pi's
//! `packages/agent/src/compaction/pruning.ts` at 4ad629ea51 (`collectSupersededResults`,
//! `collectUselessResults`).

use std::collections::HashSet;

use frank_settings::session::CompactionSettings;
use frank_tool_api::spill::is_result_handle;
use frank_types::{
    AssistantContent, Message, TextContent, ToolCall, ToolResultMessage, UserContent,
    UserMessageContent,
};

use super::compaction::blocks_text;

/// The characters of a tool result `cut_for_overflow` keeps.
const OVERFLOW_KEEP_CHARS: usize = 4_000;

/// Written over an image `cut_for_overflow` takes out.
const OVERFLOW_IMAGE_NOTICE: &str =
    "[Image removed from the live context: the request did not fit the model's context window. The session file keeps it.]";

/// Written over a read that a later read superseded.
const SUPERSEDED_NOTICE: &str = "[Superseded by a later read of this path and range.]";

/// Written over a search that found nothing and only added notes on how it searched.
const NOTHING_FOUND_NOTICE: &str = "[Nothing found. The notes on the search were removed.]";

/// Written over a wait that ended with its job still running and silent.
const SILENT_WAIT_NOTICE: &str = "[The job was still running, with no output.]";

/// Shortens old tool results in `messages`, when `s.prune_tool_results` is on. Old means before
/// the `s.prune_before_turns`-th assistant reply from the tail (every result when it is 0). The
/// first rule that applies to a result decides:
///
/// 1. A recovery read is never pruned, or the model would read the same text again: a `read` whose
///    `path` names a `skill://` entry, an `artifact://` entry or a spilled `frank-result-<hex>`
///    file.
/// 2. A read superseded by a later successful, whole read of the same path and range becomes one
///    notice line. The later read may be anywhere in the transcript.
/// 3. A result that carried nothing (`uneventful_notice`) becomes one notice line.
/// 4. A result of more than `s.prune_keep_chars` characters keeps that many, followed by one notice
///    line naming the tool and the removed count.
///
/// The results of the newest `s.prune_before_turns` replies stay whole under every rule: there the
/// model may still be comparing a file before and after its edit, and a rewrite that recent can
/// strand the signed thinking of the turn in progress. No notice is longer than the text it
/// replaces, and a notice is never replaced, so a second pass changes nothing. Only the live
/// transcript changes; the session file keeps the full text.
/// Returns how many results it pruned.
pub fn prune_tool_results(messages: &mut [Message], s: &CompactionSettings) -> usize {
    if !s.prune_tool_results {
        return 0;
    }
    let boundary = if s.prune_before_turns == 0 {
        messages.len()
    } else {
        match messages
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| matches!(message, Message::Assistant(_)))
            .nth(s.prune_before_turns - 1)
        {
            Some((index, _)) => index,
            None => return 0,
        }
    };
    let mut pruned = Vec::new();
    // The path and range of each successful, whole read seen so far, walking from the newest.
    let mut later_reads = HashSet::new();
    for answer in answers(messages).into_iter().rev() {
        let read = answer
            .call
            .filter(|_| is_text_read(answer.result))
            .and_then(ReadKey::of);
        let superseded = read.as_ref().is_some_and(|read| later_reads.contains(read));
        if let Some(read) = read
            && !is_cut_short(answer.result)
        {
            later_reads.insert(read);
        }
        if answer.index < boundary
            && let Some(text) = pruned_text(&answer, superseded, s.prune_keep_chars)
        {
            pruned.push((answer.index, text));
        }
    }
    let count = pruned.len();
    for (index, text) in pruned {
        if let Message::ToolResult(result) = &mut messages[index] {
            result.content = vec![UserContent::Text(TextContent { text })];
        }
    }
    count
}

/// Cuts every tool result in `messages` to `OVERFLOW_KEEP_CHARS` characters and a notice, and
/// replaces every image with a notice, for a request the model's window refused after compaction
/// had its chance. Unlike `prune_tool_results` it spares nothing: not the newest result, and not a
/// recovery read, because either one alone may be what does not fit. A provider refuses signed
/// thinking whose earlier messages changed, so each reply after the first change loses its signed and
/// redacted thinking, as a request does below its `thinking_floor`. Only the live transcript
/// changes. Returns whether anything was cut; a second pass cuts nothing.
pub fn cut_for_overflow(messages: &mut [Message]) -> bool {
    let mut changed = false;
    for message in messages {
        changed |= match message {
            Message::ToolResult(result) => cut_result(result),
            Message::User(user) => cut_user_images(&mut user.content),
            Message::Custom(custom) => cut_user_images(&mut custom.content),
            Message::Assistant(reply) => {
                if changed {
                    reply.content.retain(|block| {
                        !matches!(block, AssistantContent::Thinking(thinking)
                            if thinking.thinking_signature.is_some() || thinking.redacted == Some(true))
                    });
                }
                false
            }
            Message::System(_) => false,
        };
    }
    changed
}

/// `cut_for_overflow` for one tool result. A cut text becomes one block, followed by the notice of
/// each image the result held.
fn cut_result(result: &mut ToolResultMessage) -> bool {
    let cut = cut_text(
        &blocks_text(&result.content),
        &result.tool_name,
        OVERFLOW_KEEP_CHARS,
    );
    let images = cut_images(&mut result.content);
    let Some(text) = cut else {
        return images;
    };
    result.content.retain(
        |block| matches!(block, UserContent::Text(text) if text.text == OVERFLOW_IMAGE_NOTICE),
    );
    result
        .content
        .insert(0, UserContent::Text(TextContent { text }));
    true
}

fn cut_user_images(content: &mut UserMessageContent) -> bool {
    match content {
        UserMessageContent::Blocks(blocks) => cut_images(blocks),
        UserMessageContent::Text(_) => false,
    }
}

/// Replaces each image with `OVERFLOW_IMAGE_NOTICE`, and returns whether there was one.
fn cut_images(blocks: &mut [UserContent]) -> bool {
    let mut found = false;
    for block in blocks {
        if matches!(block, UserContent::Image(_)) {
            *block = UserContent::Text(TextContent {
                text: OVERFLOW_IMAGE_NOTICE.to_owned(),
            });
            found = true;
        }
    }
    found
}

/// One tool result, with its place in the transcript and the call it answers.
struct Answer<'a> {
    index: usize,
    result: &'a ToolResultMessage,
    call: Option<&'a ToolCall>,
}

/// Every tool result in transcript order. Providers reuse call ids, so a result answers the first
/// call with its id that is still open, and a reply that reuses an id closes the older call.
fn answers(messages: &[Message]) -> Vec<Answer<'_>> {
    let mut answers = Vec::new();
    let mut open: Vec<&ToolCall> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::Assistant(assistant) => {
                let calls: Vec<&ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => Some(&**call),
                        _ => None,
                    })
                    .collect();
                open.retain(|old| calls.iter().all(|call| call.id != old.id));
                open.extend(calls);
            }
            Message::ToolResult(result) => {
                let call = open
                    .iter()
                    .position(|call| call.id == result.tool_call_id)
                    .map(|at| open.remove(at));
                answers.push(Answer {
                    index,
                    result,
                    call,
                });
            }
            _ => {}
        }
    }
    answers
}

/// The text that replaces `answer`'s result, or `None` when it stays as it is.
fn pruned_text(answer: &Answer<'_>, superseded: bool, keep_chars: usize) -> Option<String> {
    if answer.call.is_some_and(is_recovery_read) {
        return None;
    }
    let text = blocks_text(&answer.result.content);
    if [SUPERSEDED_NOTICE, NOTHING_FOUND_NOTICE, SILENT_WAIT_NOTICE].contains(&text.as_str()) {
        return None;
    }
    let chars = text.chars().count();
    let notice = if superseded {
        Some(SUPERSEDED_NOTICE)
    } else {
        uneventful_notice(answer, &text)
    };
    if let Some(notice) = notice.filter(|notice| notice.chars().count() < chars) {
        return Some(notice.to_owned());
    }
    cut_text(&text, &answer.result.tool_name, keep_chars)
}

/// The first `keep_chars` characters of `text`, a result of `tool_name`, and a notice of how many
/// were removed. `None` when that would be no shorter, or when `text` is already such a cut.
fn cut_text(text: &str, tool_name: &str, keep_chars: usize) -> Option<String> {
    let chars = text.chars().count();
    if chars <= keep_chars {
        return None;
    }
    let keep = text
        .char_indices()
        .nth(keep_chars)
        .map_or(text.len(), |(index, _)| index);
    let (kept, rest) = text.split_at(keep);
    let notice = format!("\n[{tool_name} result pruned from the live context: ");
    if rest.starts_with(&notice) {
        return None;
    }
    let removed = chars - keep_chars;
    let notice =
        format!("{notice}{removed} characters removed. The session file keeps the full text.]");
    (notice.chars().count() < removed).then(|| format!("{kept}{notice}"))
}

/// What a `read` call asked for. Two calls with equal keys ask for the same lines of the same file.
#[derive(PartialEq, Eq, Hash)]
struct ReadKey<'a> {
    path: &'a str,
    offset: u64,
    limit: Option<u64>,
    summary: bool,
}

impl<'a> ReadKey<'a> {
    /// `None` for a call that is not a `read`, and for a `scheme://` address, whose text is not a
    /// file's.
    fn of(call: &'a ToolCall) -> Option<Self> {
        let path = call.arguments.get("path")?.as_str()?;
        if call.name != "read" || path.contains("://") {
            return None;
        }
        let number = |name: &str| call.arguments.get(name).and_then(|value| value.as_u64());
        Some(Self {
            path,
            // The tool counts lines from 1 and reads offset 0 as 1.
            offset: number("offset").map_or(1, |offset| offset.max(1)),
            limit: number("limit"),
            summary: call
                .arguments
                .get("summary")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        })
    }
}

/// Whether a `read` result shows the lines of one file. The tool records `startLine` only then: not
/// for an error, an image, a summary, a `raw` read, several paths in one call, or a read that moved
/// to a background job.
fn is_text_read(result: &ToolResultMessage) -> bool {
    !result.is_error
        && result
            .details
            .as_ref()
            .is_some_and(|details| details.get("startLine").is_some())
}

/// Whether a size limit cut a `read` result before the end of the range it asked for.
fn is_cut_short(result: &ToolResultMessage) -> bool {
    result
        .details
        .as_ref()
        .is_some_and(|details| details.get("truncation").is_some())
}

/// The notice for a successful result that says itself it carried nothing: a search with no match,
/// or a wait that ended with its job still running and no output yet.
fn uneventful_notice(answer: &Answer<'_>, text: &str) -> Option<&'static str> {
    if answer.result.is_error {
        return None;
    }
    let call = answer.call?;
    // The line `grep`, `ast_grep` and `find` print for an empty search. Notes follow in brackets;
    // a line without notes is short enough as it is.
    let empty_lines: &[&str] = match call.name.as_str() {
        "grep" | "ast_grep" => &["No matches found", "No matches found in the part searched"],
        "find" => &[
            "No files found matching pattern",
            "No files found matching fuzzy query",
        ],
        "wait" => return silent_wait(answer.result, text).then_some(SILENT_WAIT_NOTICE),
        "jobs" => {
            let action = call
                .arguments
                .get("action")
                .and_then(|value| value.as_str());
            return (action == Some("wait") && silent_wait(answer.result, text))
                .then_some(SILENT_WAIT_NOTICE);
        }
        _ => return None,
    };
    let (first, notes) = text.split_once("\n\n")?;
    (empty_lines.contains(&first) && notes.starts_with('[')).then_some(NOTHING_FOUND_NOTICE)
}

/// Whether a job wait ended with the job running and nothing printed. The tool prints the job's
/// head, its output, then why the wait ended.
fn silent_wait(result: &ToolResultMessage, text: &str) -> bool {
    let running = result
        .details
        .as_ref()
        .and_then(|details| details.get("running"))
        .and_then(|running| running.as_bool())
        == Some(true);
    running
        && text
            .rsplit_once("\n\n(no output)")
            .is_some_and(|(_, ending)| {
                ending.is_empty()
                    || ending.starts_with("\n\nA message arrived, so the wait ended.")
                    || ending.starts_with("\n\nWait capped at ")
            })
}

/// Whether a call is a `read` that brings back text the model has to keep whole.
fn is_recovery_read(call: &ToolCall) -> bool {
    call.name == "read"
        && call
            .arguments
            .get("path")
            .and_then(|path| path.as_str())
            .is_some_and(|path| {
                path.split(|c: char| c == ';' || c.is_whitespace())
                    .any(is_recovery_entry)
            })
}

/// Whether one entry of a `read` path brings back text the model has to keep whole.
fn is_recovery_entry(entry: &str) -> bool {
    if entry.starts_with("skill://") || entry.starts_with("artifact://") {
        return true;
    }
    let file = entry.rsplit_once('/').map_or(entry, |(_, file)| file);
    is_result_handle(file.split_once(':').map_or(file, |(name, _)| name))
}
