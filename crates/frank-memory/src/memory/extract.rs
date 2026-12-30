//! The reconcile pass: one model call over a finished session, which returns the entries to add and
//! the stored entries a newer fact supersedes.
//!
//! Donor: a reference harness's `packages/coding-agent/src/prompts/memories/stage_one_system.md` (the extractor
//! contract) and `consolidation.md` (the supersede rules), merged into one call so extraction and
//! invalidation read the same store.

use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;

use super::{Kind, MemoryEntry, MemoryTexts, store::Op};

/// The system turn of the extraction call, `Text::MemoryExtractSystem`.
pub fn system(texts: &MemoryTexts) -> &str {
    texts.extract_system.as_str()
}

/// The one user message of the call: what is already stored, then the session. The user turn is
/// `Text::MemoryExtractInput`, with placeholders `{project}`, `{store}`, `{entries}`, `{conversation}`.
pub fn input(
    project: Option<&str>,
    store: &Path,
    entries: &[MemoryEntry],
    conversation: &str,
    texts: &MemoryTexts,
) -> String {
    let stored = if entries.is_empty() {
        "none".to_owned()
    } else {
        entries
            .iter()
            .map(|entry| format!("- {} | {} | {}", entry.id, entry.kind.as_str(), entry.text))
            .collect::<Vec<_>>()
            .join("\n")
    };
    texts
        .extract_input
        .as_str()
        .replace("{project}", project.unwrap_or("none"))
        .replace("{store}", &store.display().to_string())
        .replace("{entries}", &stored)
        .replace("{conversation}", conversation)
}

/// The ops a reply asks for, from the first JSON object in it that carries an `ops` array with a
/// usable op (or an empty one). Each op is decoded on its own, and a bad one is rejected with a
/// warning. A broken or cut-off reply keeps the ops that arrived whole. A reply with no usable op
/// and no empty `ops` is an error.
pub fn parse(reply: &str) -> Result<Vec<Op>> {
    #[derive(serde::Deserialize)]
    struct Reply {
        ops: Vec<Value>,
    }
    let mut unusable = None;
    let mut first_error = None;
    for (start, _) in reply.match_indices('{') {
        let mut objects = serde_json::Deserializer::from_str(&reply[start..]).into_iter::<Reply>();
        match objects.next() {
            Some(Ok(found)) => {
                let (ops, rejections) = decode(&found.ops);
                if !ops.is_empty() || rejections.is_empty() {
                    warn_rejected(&rejections);
                    return Ok(ops);
                }
                unusable.get_or_insert_with(|| rejections.join("; "));
            }
            Some(Err(error)) => {
                first_error.get_or_insert(error);
            }
            None => {}
        }
    }
    if let Some(rejections) = unusable {
        bail!("memory extraction reply holds no usable op: {rejections}");
    }
    let error = first_error
        .or_else(|| serde_json::from_str::<Reply>(reply).err())
        .map_or_else(|| "no `{` in the reply".to_owned(), |error| error.to_string());
    let (ops, rejections) = decode(&complete_ops(reply));
    if !ops.is_empty() {
        eprintln!(
            "frank: warning: memory extraction: broken reply ({error}); kept {} ops, the rest of the reply is lost",
            ops.len()
        );
        warn_rejected(&rejections);
        return Ok(ops);
    }
    let rejections: String = rejections.iter().map(|r| format!("; {r}")).collect();
    let head: String = reply.chars().take(EXCERPT_CHARS).collect();
    bail!("memory extraction reply holds no JSON object with an `ops` array: {error}{rejections}: {head:?}")
}

/// The usable ops, and one line for each rejected one: its position, its start and why.
fn decode(values: &[Value]) -> (Vec<Op>, Vec<String>) {
    let mut ops = Vec::new();
    let mut rejections = Vec::new();
    for (position, value) in (1..).zip(values) {
        let op = match add_with_unknown_kind(value) {
            Some(as_fact) => Op::deserialize(as_fact),
            None => Op::deserialize(value),
        };
        match op {
            Ok(op) => ops.push(op),
            Err(error) => {
                let head: String = value.to_string().chars().take(EXCERPT_CHARS).collect();
                rejections.push(format!("rejected op {position} {head}: {error}"));
            }
        }
    }
    (ops, rejections)
}

/// An `add` whose `kind` is a string `Kind` does not know, rewritten to a fact so the note is kept.
fn add_with_unknown_kind(value: &Value) -> Option<Value> {
    let kind = value.get("kind").filter(|kind| kind.is_string())?;
    if value.get("op")?.as_str()? != "add" || Kind::deserialize(kind).is_ok() {
        return None;
    }
    let mut as_fact = value.clone();
    as_fact["kind"] = Value::from(Kind::Fact.as_str());
    Some(as_fact)
}

fn warn_rejected(rejections: &[String]) {
    for rejection in rejections {
        eprintln!("frank: warning: memory extraction: {rejection}");
    }
}

/// The elements of the first `{"ops": [` that parse whole, up to the first that does not.
fn complete_ops(reply: &str) -> Vec<Value> {
    let array = reply.match_indices('{').find_map(|(start, _)| {
        reply[start + 1..]
            .trim_start()
            .strip_prefix("\"ops\"")?
            .trim_start()
            .strip_prefix(':')?
            .trim_start()
            .strip_prefix('[')
    });
    let mut ops = Vec::new();
    let Some(mut rest) = array else {
        return ops;
    };
    loop {
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        let Some(Ok(value)) = values.next() else {
            break;
        };
        ops.push(value);
        let Some(next) = rest[values.byte_offset()..].trim_start().strip_prefix(',') else {
            break;
        };
        rest = next;
    }
    ops
}

/// How much of a rejected reply or op is quoted.
const EXCERPT_CHARS: usize = 200;
