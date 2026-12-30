//! Learns proposed settings and instructions from an old harness's session folder. The miner reads
//! `.jsonl` transcripts of the `claude` source under a directory and counts the patterns that point at a
//! standing instruction or a setting. It is local only: it calls no model and edits no settings.
//! Nothing is written until [`accept`] is called with the ranks to record.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result, bail};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

/// Most evidence lines a proposal keeps. Its count still counts every match.
const EVIDENCE_LINES: usize = 5;
/// Longest evidence text, in characters.
const EVIDENCE_CHARS: usize = 180;
/// Longest bucket key, in characters.
const KEY_CHARS: usize = 160;
/// User text containing one of these, case-insensitively, is an instruction.
const INSTRUCTION_WORDS: [&str; 9] = [
    "don't",
    "do not",
    "never",
    "stop doing",
    "i said",
    "i told you",
    "wrong",
    "not what i",
    "again",
];
const INTERRUPTED: &str = "[Request interrupted by user]";

/// One matching line: its file relative to the scanned directory, its 1-based line and its redacted
/// text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evidence {
    pub file: String,
    pub line: u32,
    pub text: String,
}

/// One proposal: what to add, how many lines matched and up to five of them as evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub kind: String,
    pub title: String,
    pub count: u32,
    pub evidence: Vec<Evidence>,
}

/// Proposals keyed by their kind and their bucket key. The first match sets the title.
type Buckets = HashMap<(&'static str, String), Proposal>;

/// Mines the `.jsonl` transcripts under `dir` and returns each proposal whose bucket reaches `min`,
/// ranked by count, then kind, then title. Only the first `max_files` files, in path order, are read.
pub fn scan(dir: &Path, source: &str, min: u32, max_files: u32) -> Result<Vec<Proposal>> {
    if source != "claude" {
        bail!("intake supports --from claude only");
    }
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let mut files = Vec::new();
    collect_jsonl(dir, &mut files)?;
    files.sort();
    files.truncate(max_files as usize);

    let mut buckets = Buckets::new();
    for path in &files {
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let file = path.strip_prefix(dir).unwrap_or(path).display().to_string();
        mine_file(&file, &text, &mut buckets)?;
    }

    let mut proposals: Vec<Proposal> = buckets
        .into_values()
        .filter(|proposal| proposal.count >= min)
        .collect();
    proposals.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.title.cmp(&b.title))
    });
    Ok(proposals)
}

/// Appends each proposal ranked `ranks` (1-based) to `agent_dir/intake/change-log.jsonl` and returns
/// that file's path. Every rank is checked before the first line is written.
pub fn accept(agent_dir: &Path, proposals: &[Proposal], ranks: &[u32]) -> Result<PathBuf> {
    let mut picked = Vec::with_capacity(ranks.len());
    for &rank in ranks {
        let Some(proposal) = (rank as usize)
            .checked_sub(1)
            .and_then(|index| proposals.get(index))
        else {
            bail!(
                "rank {rank} is not a proposal: there are {} proposals",
                proposals.len()
            );
        };
        picked.push((rank, proposal));
    }
    let dir = agent_dir.join("intake");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("change-log.jsonl");
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let at = chrono::Utc::now().to_rfc3339();
    for (rank, proposal) in picked {
        let entry = json!({
            "at": at,
            "rank": rank,
            "kind": proposal.kind,
            "title": proposal.title,
            "count": proposal.count,
            "evidence": proposal.evidence,
        });
        writeln!(log, "{entry}").with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(path)
}

/// Collects the `.jsonl` files under `dir`, recursively. Symbolic links are not followed.
fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading {}", path.display()))?;
        if file_type.is_dir() {
            collect_jsonl(&path, out)?;
        } else if file_type.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl"))
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Counts the matches in one transcript. Blank lines, lines that are not JSON objects and records
/// that are not a user or assistant message, or that are sidechain or meta, are skipped.
fn mine_file(file: &str, text: &str, buckets: &mut Buckets) -> Result<()> {
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for (index, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let Some(role) = record.get("type").and_then(Value::as_str) else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        if flag(&record, "isSidechain") || flag(&record, "isMeta") {
            continue;
        }
        let Some(content) = record
            .get("message")
            .and_then(|message| message.get("content"))
        else {
            continue;
        };
        let blocks: Vec<Value> = match content {
            Value::String(text) => vec![json!({ "type": "text", "text": text })],
            Value::Array(items) => items.clone(),
            _ => continue,
        };
        let at = Evidence {
            file: file.to_owned(),
            line: u32::try_from(index + 1).with_context(|| format!("{file} has too many lines"))?,
            text: String::new(),
        };
        for block in blocks.iter().filter_map(Value::as_object) {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let Some(text) = block.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    mine_text(
                        role,
                        text,
                        &Evidence {
                            text: first_line(text),
                            ..at.clone()
                        },
                        buckets,
                    );
                }
                Some("tool_use") => {
                    if let (Some(id), Some(name)) = (
                        block.get("id").and_then(Value::as_str),
                        block.get("name").and_then(Value::as_str),
                    ) {
                        tool_names.insert(id.to_owned(), name.to_owned());
                    }
                }
                Some("tool_result") if flag(block, "is_error") => {
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let name = tool_names
                        .get(id)
                        .map_or("unknown", String::as_str)
                        .to_owned();
                    let shown = first_line(&result_text(block));
                    let title = format!("Review tool friction for {name}: failed tool results.");
                    note(
                        buckets,
                        "setting",
                        name,
                        title,
                        Evidence {
                            text: shown,
                            ..at.clone()
                        },
                    );
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Applies the text rules to one text block of a user or assistant message.
fn mine_text(role: &str, text: &str, at: &Evidence, buckets: &mut Buckets) {
    let lower = text.to_lowercase();
    if role == "user" {
        if INSTRUCTION_WORDS.iter().any(|word| lower.contains(word)) {
            let key = collapsed(text);
            let title = format!("Add instruction: {}", at.text);
            note(buckets, "instruction", key, title, at.clone());
        }
        if text.trim() == INTERRUPTED {
            let title = "Add instruction: treat an interrupted request as abandoned; do not continue that task.".to_owned();
            note(
                buckets,
                "instruction",
                INTERRUPTED.to_owned(),
                title,
                at.clone(),
            );
        }
    }
    let denied = ["denied", "not allowed", "don't"]
        .iter()
        .any(|word| lower.contains(word));
    if lower.contains("permission") && denied {
        let title = "Review permission denials before retrying the same call.".to_owned();
        note(
            buckets,
            "setting",
            "permission".to_owned(),
            title,
            at.clone(),
        );
    }
}

/// Adds one match to its bucket, creating the bucket with `title` on the first match.
fn note(buckets: &mut Buckets, kind: &'static str, key: String, title: String, at: Evidence) {
    let bucket = buckets.entry((kind, key)).or_insert_with(|| Proposal {
        kind: kind.to_owned(),
        title,
        count: 0,
        evidence: Vec::new(),
    });
    bucket.count += 1;
    if bucket.evidence.len() < EVIDENCE_LINES {
        bucket.evidence.push(at);
    }
}

fn flag(object: &serde_json::Map<String, Value>, key: &str) -> bool {
    object.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The text of a tool result: its string content, or its text blocks joined by newlines.
fn result_text(block: &serde_json::Map<String, Value>) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The first line of `text`, trimmed, redacted and cut to the evidence length.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    redact(line).chars().take(EVIDENCE_CHARS).collect()
}

/// `text` with its whitespace collapsed and lowercased, cut to the key length.
fn collapsed(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .take(KEY_CHARS)
        .collect()
}

/// `text` with bearer tokens, hyphenated `sk-` keys and `api_key` / `token` values replaced by REDACTED.
fn redact(text: &str) -> String {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+", "REDACTED"),
            (r"sk-[A-Za-z0-9_-]{8,}", "REDACTED"),
            (
                r"(?i)(api_key|token)\s*[:=]\s*[^\s&\x22',;]+",
                "${1}=REDACTED",
            ),
        ]
        .into_iter()
        .map(|(pattern, replacement)| {
            (
                Regex::new(pattern).expect("a built-in redaction pattern compiles"),
                replacement,
            )
        })
        .collect()
    });
    rules
        .iter()
        .fold(text.to_owned(), |text, (regex, replacement)| {
            regex.replace_all(&text, *replacement).into_owned()
        })
}
