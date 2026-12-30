//! The carried-context block: the commands and the asks, kept by the harness rather than the model.
//!
//! A compaction summary is model text, and a model asked to rewrite a summary leaves out what it
//! judges unimportant: the exact command it ran and the request it was answering are the two things
//! that drop first, and once they are gone from a stored summary the session cannot recover them.
//! This block is written from the session record instead. It rides in the summary request as well,
//! so a span larger than the request's byte budget still hands the model the calls its oldest part
//! holds, and a later compaction reads the block back out of the previous summary and writes it
//! again instead of trusting a rewrite. Only the file contents a write or edit call carries are cut;
//! commands, briefs, messages, paths and asks stay whole, within the block's budget. The session's
//! opening message, its first ask, is written verbatim in a section of its own at the head of the
//! block, with an allowance of its own, so the asks dropping from the oldest end never take it. It is
//! known only from the previous block's opening section, or, with no previous summary at all, from the
//! session's first ask; any other previous summary leaves it unknown and no opening is written.
//!
//! Source: none (new code). The anchor idea follows the reference agent's
//! `session_engine/compaction_exec.rs` (`build_summarization_request`), which rides a retained-state
//! block beside the previous summary.

use std::borrow::Cow;

use frank_config::app::CompactionLimits;
use frank_types::{AssistantContent, Message};

use super::super::store::user_message_text;
use super::tool_args::with_file_content_cut;
use super::{format_call, summary_input_bytes};

/// The markers around the block. The opening one carries the two newlines that separate it from the
/// summary text above it, so appending the block never needs a separator of its own.
const CARRIED_OPEN: &str = "\n\n<carried-context>";
const CARRIED_CLOSE: &str = "</carried-context>";
const CARRIED_OPENING: &str = "### Opening message (verbatim)";
const CARRIED_CALLS: &str = "### Tool calls (verbatim, oldest first)";
const CARRIED_ASKS: &str = "### Asks (verbatim, oldest first)";
/// The text either side of the count in the line that says how many items the budget dropped.
const MARKER_OPEN: &str = "[... ";
const MARKER_CLOSE: &str = " older items dropped to fit the summary budget]";

/// The chars the carried-context block's asks and calls may take: the summary's own history budget,
/// but never more than a quarter of the room the summary request has for its conversation. The
/// opening message takes at most another quarter, since `carry_context` gives it an allowance of the
/// same size, so the block as a whole stays within half that room and cannot by itself push the
/// request past a small model's window. A prompt that leaves no room at all carries nothing, and a
/// window of 0 is no limit.
pub(super) fn carried_budget(
    window: u64,
    output: Option<u64>,
    lim: &CompactionLimits,
    fixed: usize,
    history_chars: usize,
) -> usize {
    let room = summary_input_bytes(window, output, lim, fixed).map_or(0, |room| room / 4);
    history_chars.min(room)
}

/// The carried-context body for this compaction: the previous block's items with the span's own,
/// deduped newest-last, within `max_chars`, and the session's opening message ahead of them. An item
/// is one tool call rendered as `format_call` renders it, with each string of file content
/// (`with_file_content_cut`) cut at `args_max_chars` and every other argument, such as a command, a
/// path or a brief, kept verbatim; or a user message in the user's own words. Only a `Message::User`
/// can be an ask. Harness messages are custom messages, and the type decides it, not the text: the
/// agent loop writes its reminders, job notices, mail pointers and failure notes as custom messages,
/// while an order always arrives as a user message. A message that is nothing but harness delivery
/// is not an ask either. Items are collected oldest first, the previous block's before the span's and
/// the split turn's prefix last, and `format_carried` alone applies the budget.
pub(super) fn carry_context(
    previous: Option<&str>,
    span: &[Message],
    turn_prefix: &[Message],
    max_chars: usize,
    args_max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut carried = previous.map_or_else(Carried::default, carried_items);
    for message in span.iter().chain(turn_prefix) {
        match message {
            Message::Assistant(reply) => {
                for block in &reply.content {
                    let AssistantContent::ToolCall(call) = block else {
                        continue;
                    };
                    let call = with_file_content_cut(call, args_max_chars);
                    let rendered = clip(format_call(&call).trim(), max_chars);
                    if !rendered.is_empty() {
                        carried.calls.items.push(rendered);
                    }
                }
            }
            Message::User(user) => {
                push_ask(
                    &mut carried.asks.items,
                    &user_message_text(&user.content),
                    max_chars,
                );
            }
            _ => {}
        }
    }
    // The opening is known only from the previous block's opening section, or, with no previous
    // summary at all, from this span's first ask. Any other previous summary leaves it unknown.
    if carried.opening.is_none() && previous.is_none() && !carried.asks.items.is_empty() {
        carried.opening = Some(carried.asks.items.remove(0));
    }
    format_carried(&carried, max_chars)
}

/// One section of the block: its items, oldest first, and how many older ones earlier compactions
/// dropped from it.
#[derive(Default)]
struct Section {
    items: Vec<String>,
    dropped: usize,
}

/// The content of the carried-context block: the session's opening message, if it is known, and its
/// asks and tool calls.
#[derive(Default)]
struct Carried {
    opening: Option<String>,
    asks: Section,
    calls: Section,
}

/// The section of the block a reader is in.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Opening,
    Asks,
    Calls,
}

/// `text` cut to at most `max_chars` chars on a character boundary, with trailing space dropped.
fn clip(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// One ask from a user message's text, kept whole: the opening of a message is not the ask, which
/// is why an excerpt of it lost the user's requests. A message that is nothing but harness delivery
/// is not an ask, and a message that carries a delivery block and the user's own words below it is.
fn push_ask(asks: &mut Vec<String>, text: &str, max_chars: usize) {
    let text = text.trim();
    if text.is_empty() || harness_only(text) {
        return;
    }
    let kept = clip(text, max_chars);
    if !kept.is_empty() {
        asks.push(kept);
    }
}

/// Whether `text` is nothing but tag-delimited harness delivery (`<system-notice>`, `<mail-pointers>`,
/// `<session-history>`): true when every non-whitespace character sits inside a tag block. Any text
/// outside the tags makes the message the user's own, and a tag that is never closed runs to the end
/// of the message, so the doubt falls on the side of carrying the text: an ask is never lost to a
/// malformed delivery block.
fn harness_only(text: &str) -> bool {
    let mut depth = 0_usize;
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        if depth == 0 && !rest[..at].trim().is_empty() {
            return false;
        }
        let Some(end) = rest[at..].find('>') else {
            return true;
        };
        let tag = &rest[at + 1..at + end];
        if tag.starts_with('/') {
            depth = depth.saturating_sub(1);
        } else if !tag.ends_with('/') {
            depth += 1;
        }
        rest = &rest[at + end + 1..];
    }
    rest.trim().is_empty()
}

/// The block `carried` as it is appended to the stored summary. Empty when nothing is carried.
pub(super) fn carried_block(carried: &str) -> String {
    if carried.is_empty() {
        return String::new();
    }
    let mut out = String::from(CARRIED_OPEN);
    out.push('\n');
    out.push_str(carried);
    out.push('\n');
    out.push_str(CARRIED_CLOSE);
    out
}

/// The carried-context section of the summary request, empty when nothing is carried.
pub(super) fn carried_section(carried: &str) -> String {
    if carried.is_empty() {
        return String::new();
    }
    let mut out = String::from("<carried-context>\n");
    out.push_str(carried);
    out.push_str("\n</carried-context>\n\n");
    out
}

/// The carried-context block a stored `summary` holds; empty when it holds none. Reading stops at
/// the block's closing tag on a line of its own, and an item is always one line, so text inside an
/// item can neither end the block nor start a second item.
fn carried_items(summary: &str) -> Carried {
    let Some(start) = summary.find(CARRIED_OPEN) else {
        return Carried::default();
    };
    let mut carried = Carried::default();
    let mut part = Part::Asks;
    for line in summary[start + CARRIED_OPEN.len()..].lines() {
        let line = line.trim_end();
        if line.trim() == CARRIED_CLOSE {
            break;
        }
        if line == CARRIED_OPENING {
            part = Part::Opening;
            continue;
        }
        if line == CARRIED_CALLS {
            part = Part::Calls;
            continue;
        }
        if line == CARRIED_ASKS {
            part = Part::Asks;
            continue;
        }
        let section = match part {
            Part::Opening => {
                if let Some(item) = line.strip_prefix("- ")
                    && carried.opening.is_none()
                {
                    carried.opening = Some(unescape_item(item));
                }
                continue;
            }
            Part::Asks => &mut carried.asks,
            Part::Calls => &mut carried.calls,
        };
        if let Some(item) = line.strip_prefix("- ") {
            let item = unescape_item(item);
            if part == Part::Calls || !is_context_meter(&item) {
                section.items.push(item);
            }
        } else if let Some(dropped) = marker_count(line) {
            section.dropped = dropped;
        }
    }
    carried
}

/// Whether a stored ask is a whole context-meter line, which older blocks kept as an ask. The line may
/// end with the new_context hint the loop adds at 70% or more.
fn is_context_meter(item: &str) -> bool {
    let Some(rest) = item.strip_prefix("Context: ") else {
        return false;
    };
    let Some((_, tail)) = rest.split_once(" tokens used (") else {
        return false;
    };
    let Some((percent, after)) = tail.split_once("%).") else {
        return false;
    };
    !item.contains('\n')
        && !percent.is_empty()
        && percent.bytes().all(|byte| byte.is_ascii_digit())
        && (after.is_empty() || after.starts_with(" new_context can continue"))
}

/// One item as the single line the block stores. A newline would read as a second item, so it is
/// escaped, and the escape character itself is escaped first so a round trip is exact.
fn escape_item(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// The inverse of `escape_item`: one stored line back as the item it came from.
fn unescape_item(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `summary` without its carried-context block, which the harness writes again from the span.
pub(super) fn without_carried(summary: &str) -> &str {
    summary
        .find(CARRIED_OPEN)
        .map_or(summary, |at| &summary[..at])
}

/// `items` with exact duplicates removed, each kept at its newest position.
fn newest_unique(items: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for item in items.iter().rev() {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out.reverse();
    out
}

/// A carried-context body: the opening message first, then the asks and the tool calls, within
/// `max_chars`. The opening has an allowance of its own of `max_chars`, so it takes no room from the
/// rest: it is clipped to that and never dropped. The asks take up to three quarters of `max_chars`
/// and the tool calls what is left: a call can be found again in the session record and the kept tail,
/// while a dropped ask cannot be recovered. Items over the room are dropped from the oldest end, so a
/// session loses its oldest items, never its newest.
fn format_carried(carried: &Carried, max_chars: usize) -> String {
    let mut out = String::new();
    if let Some(opening) = &carried.opening {
        out.push_str(CARRIED_OPENING);
        out.push_str("\n- ");
        out.push_str(&escape_item(&clip(opening, max_chars)));
        out.push('\n');
    }
    let used = append_items(
        &mut out,
        CARRIED_ASKS,
        &newest_unique(&carried.asks.items),
        carried.asks.dropped,
        max_chars.saturating_sub(max_chars / 4),
    );
    append_items(
        &mut out,
        CARRIED_CALLS,
        &newest_unique(&carried.calls.items),
        carried.calls.dropped,
        max_chars.saturating_sub(used),
    );
    out.trim_end().to_owned()
}

/// `heading` and the newest `items` that fit `room` chars, appended to `out`; the chars used are
/// returned. An item that does not fit is dropped from the oldest end and counted in a marker, so
/// nothing leaves silently, and the newest item is kept clipped rather than dropped, so a single
/// item larger than the whole room still leaves the newest state behind. The marker counts the
/// `earlier` drops too, so it names every item the section has lost. A section with no items still
/// writes its heading and marker when `earlier` is above 0, so the count survives the next read; it
/// writes nothing when it has neither items nor earlier drops.
fn append_items(
    out: &mut String,
    heading: &str,
    items: &[String],
    earlier: usize,
    room: usize,
) -> usize {
    if room == 0 || (items.is_empty() && earlier == 0) {
        return 0;
    }
    let heading_chars = heading.chars().count() + 1;
    // Escaping does not depend on the room, so each item is escaped once for all the passes below.
    let escaped: Vec<String> = items.iter().map(|item| escape_item(item)).collect();
    // The marker's width depends on how many items did not fit and the fit depends on the marker,
    // so settle the two together. A wider marker only drops more items, so this ends.
    let mut marker_chars = dropped_marker(earlier).chars().count();
    let mut settled = None;
    for _ in 0..3 {
        let room_left = room.saturating_sub(heading_chars + marker_chars);
        let (kept, dropped) = fit_items(&escaped, room_left);
        let width = dropped_marker(earlier + dropped).chars().count();
        if width == marker_chars {
            settled = Some((kept, earlier + dropped));
            break;
        }
        marker_chars = width;
    }
    let Some((kept, dropped)) = settled else {
        return 0;
    };
    let mut used = heading_chars + marker_chars;
    out.push_str(heading);
    out.push('\n');
    if dropped > 0 {
        out.push_str(&dropped_marker(dropped));
    }
    for item in kept.iter().rev() {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
        used += item.chars().count() + 3;
    }
    used
}

/// The newest `escaped` items that fit `room` chars, as the escaped lines the block stores, and how
/// many did not fit. The newest item is kept clipped when it alone is over `room`.
fn fit_items(escaped: &[String], room: usize) -> (Vec<Cow<'_, str>>, usize) {
    let mut kept: Vec<Cow<'_, str>> = Vec::new();
    let mut used = 0_usize;
    let mut dropped = 0_usize;
    for item in escaped.iter().rev() {
        let size = item.chars().count() + 3;
        if used + size <= room {
            used += size;
            kept.push(Cow::Borrowed(item.as_str()));
            continue;
        }
        if kept.is_empty() && room > 8 {
            let clipped = clip(item, room.saturating_sub(3));
            if !clipped.is_empty() {
                used += clipped.chars().count() + 3;
                kept.push(Cow::Owned(clipped));
                continue;
            }
        }
        dropped += 1;
    }
    (kept, dropped)
}

/// The line naming how many items the budget dropped; empty when it dropped none.
fn dropped_marker(dropped: usize) -> String {
    if dropped == 0 {
        return String::new();
    }
    let mut marker = String::from(MARKER_OPEN);
    marker.push_str(&dropped.to_string());
    marker.push_str(MARKER_CLOSE);
    marker.push('\n');
    marker
}

/// The count a stored `dropped_marker` line names.
fn marker_count(line: &str) -> Option<usize> {
    line.strip_prefix(MARKER_OPEN)?
        .strip_suffix(MARKER_CLOSE)?
        .parse()
        .ok()
}
