//! Pi-format session files: the version 1 and 2 to 3 line migrations, the foreign preamble check,
//! and the single-line entry read.

use super::*;

/// A session file read without touching it: its header, each line that parses as an entry, the
/// lines that were skipped, the byte offset of a torn last line when there is one, and whether the
/// last line ended in a newline. The line text is dropped with the parse: no reader of a parsed
/// file wants it back, and keeping it cost a copy of the whole file per open.
pub(super) struct ParsedFile<E = (SessionEntry, Option<Span>)> {
    pub(super) header: SessionHeader,
    /// Each entry as the parser mapped it. By default this is the entry with the span of its line,
    /// `None` when the bytes parsed are not the file's content (a migration the file was not
    /// rewritten with).
    pub(super) entries: Vec<E>,
    pub(super) tombstones: Vec<Tombstone>,
    pub(super) torn_at: Option<u64>,
    pub(super) terminated: bool,
}

/// A line that is a JSON object whose `type` is a string other than `session`: the title record
/// that precedes the header in a file another tool wrote.
pub fn is_foreign_preamble(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("type")?.as_str().map(|kind| kind != "session"))
        .unwrap_or(false)
}

/// The entry a body line holds, as `open_read_only` keeps it: `None` for a blank line, for a
/// mid-file `session` marker, and for a line that does not parse as an entry.
pub fn parse_entry_line(line: &str) -> Option<SessionEntry> {
    if line.trim().is_empty() {
        return None;
    }
    parse_entry(line)
        .ok()
        .filter(|entry| !SessionManager::is_session_marker(entry))
}

/// One line of a pi session file as the migration sees it. Lines that are not JSON objects are
/// copied through byte for byte; an object is re-serialized only when a migration changed it.
enum PiLine<'a> {
    Verbatim(&'a [u8]),
    Object {
        body: &'a [u8],
        tail: &'a [u8],
        value: serde_json::Map<String, Value>,
        changed: bool,
    },
}

impl<'a> PiLine<'a> {
    fn read(segment: &'a [u8]) -> Self {
        let body_len = segment.trim_ascii_end().len();
        let (body, tail) = segment.split_at(body_len);
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(value)) => Self::Object {
                body,
                tail,
                value,
                changed: false,
            },
            _ => Self::Verbatim(segment),
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Verbatim(bytes) => out.extend_from_slice(bytes),
            Self::Object {
                body,
                tail,
                value,
                changed,
            } => {
                if *changed {
                    out.extend_from_slice(&serde_json::to_vec(value)?);
                } else {
                    out.extend_from_slice(body);
                }
                out.extend_from_slice(tail);
            }
        }
        Ok(())
    }
}

/// The version a pi migration starts from, when `line`, a file's first non-blank line with its
/// newline, is a session header older than the current version. `None` when no migration is due.
/// Both the whole-buffer parse and the streaming parse decide migration with this, so they agree.
pub(super) fn pi_migration_due(line: &[u8]) -> Option<u64> {
    let Ok(Value::Object(header)) = serde_json::from_slice::<Value>(line) else {
        return None;
    };
    if object_type(&header) != Some("session") {
        return None;
    }
    let version = header.get("version").and_then(Value::as_u64).unwrap_or(1);
    (version < u64::from(CURRENT_SESSION_VERSION)).then_some(version)
}

/// The migrated bytes, or `None` when the file is not a session file or its header is already at
/// the current version.
pub(super) fn migrate_pi_session_lines(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let segments: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let Some(first) = segments
        .iter()
        .position(|segment| !segment.trim_ascii().is_empty())
    else {
        return Ok(None);
    };
    let Some(version) = pi_migration_due(segments[first]) else {
        return Ok(None);
    };
    let mut lines: Vec<PiLine> = segments.iter().copied().map(PiLine::read).collect();
    // Indexes of the non-blank lines, header first. Pi's `firstKeptEntryIndex` counts these.
    let order: Vec<usize> = (0..segments.len())
        .filter(|&at| !segments[at].trim_ascii().is_empty())
        .collect();
    if version < 2 {
        migrate_v1_to_v2(&mut lines, &order);
    }
    if version < 3 {
        migrate_v2_to_v3(&mut lines, &order);
    }
    let mut out = Vec::with_capacity(bytes.len());
    for line in &lines {
        line.write_to(&mut out)?;
    }
    Ok(Some(out))
}

fn object_type(value: &serde_json::Map<String, Value>) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

/// A session entry id: the last 8 hex digits of a v4 UUID, as pi's `generateId` takes the last 8
/// characters of `crypto.randomUUID()`. Unique within `taken`.
fn fresh_pi_id(taken: &mut HashSet<String>) -> String {
    loop {
        let hex = Uuid::new_v4().simple().to_string();
        let id = hex[hex.len() - 8..].to_owned();
        if taken.insert(id.clone()) {
            return id;
        }
    }
}

/// Pi's `migrateV1ToV2` (session-migrations.ts:14-38): each non-session line gets an `id` and a
/// `parentId` chained to the line before it. A compaction's `firstKeptEntryIndex` counts lines from
/// the header at 0 and becomes the `firstKeptEntryId` of the line it names, when that line is
/// already in the file. Pi declares an id set and never fills it; this one holds the ids given out.
fn migrate_v1_to_v2(lines: &mut [PiLine], order: &[usize]) {
    let mut taken = HashSet::new();
    // The id given to each line of `order`, `None` for a line that got none.
    let mut ids: Vec<Option<String>> = Vec::with_capacity(order.len());
    let mut prev_id = Value::Null;
    for &at in order {
        let PiLine::Object { value, changed, .. } = &mut lines[at] else {
            ids.push(None);
            continue;
        };
        if object_type(value) == Some("session") {
            ids.push(None);
            continue;
        }
        let id = fresh_pi_id(&mut taken);
        value.insert("id".to_owned(), Value::String(id.clone()));
        value.insert("parentId".to_owned(), prev_id);
        prev_id = Value::String(id.clone());
        *changed = true;
        ids.push(Some(id));
        if object_type(value) == Some("compaction")
            && let Some(index) = value.get("firstKeptEntryIndex").and_then(Value::as_u64)
        {
            value.remove("firstKeptEntryIndex");
            let kept = usize::try_from(index)
                .ok()
                .and_then(|index| ids.get(index))
                .cloned()
                .flatten();
            if let Some(kept) = kept {
                value.insert("firstKeptEntryId".to_owned(), Value::String(kept));
            }
        }
    }
}

/// Pi's `migrateV2ToV3` (session-migrations.ts:43-57): every session line takes version 3, and a
/// `hookMessage` role becomes `custom`. Frank's `Message` has no `custom` role, so that line parses
/// as a tombstone, which is how pi shows an unknown role.
fn migrate_v2_to_v3(lines: &mut [PiLine], order: &[usize]) {
    for &at in order {
        let PiLine::Object { value, changed, .. } = &mut lines[at] else {
            continue;
        };
        if object_type(value) == Some("session") {
            value.insert("version".to_owned(), Value::from(CURRENT_SESSION_VERSION));
            *changed = true;
        } else if object_type(value) == Some("message") {
            let hook = value
                .get_mut("message")
                .and_then(Value::as_object_mut)
                .filter(|message| {
                    message.get("role").and_then(Value::as_str) == Some("hookMessage")
                });
            if let Some(message) = hook {
                message.insert("role".to_owned(), Value::from("custom"));
                *changed = true;
            }
        }
    }
}
