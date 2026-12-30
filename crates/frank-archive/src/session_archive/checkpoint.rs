use super::*;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// How much of a file's head and tail a checkpoint's `head_hash` and `tail_hash` cover.
const HEAD_BYTES: u64 = 4 * 1024;

/// How far `last_newline_end` reads back at a time.
const SCAN_CHUNK: usize = 64 * 1024;

/// An `archived_file` row: where the archive's last read of the file stopped.
pub(crate) struct Checkpoint {
    pub(crate) workspace: String,
    pub(crate) session_id: String,
    pub(crate) name: String,
    pub(crate) seq: i64,
    pub(crate) parsed_bytes: i64,
    pub(crate) head_hash: String,
    pub(crate) tail_hash: String,
    pub(crate) roles: String,
    /// The turn source the file's last entry continues: the label of its last trigger row.
    pub(crate) turn: String,
}

pub(super) fn read_checkpoint(conn: &Connection, file: &str) -> anyhow::Result<Option<Checkpoint>> {
    Ok(conn
        .prepare_cached(
            "SELECT workspace, session_id, name, seq, parsed_bytes, head_hash, tail_hash, roles, turn \
             FROM archived_file WHERE path = ?1",
        )?
        .query_row(
            params![file],
            |row| {
                Ok(Checkpoint {
                    workspace: row.get(0)?,
                    session_id: row.get(1)?,
                    name: row.get(2)?,
                    seq: row.get(3)?,
                    parsed_bytes: row.get(4)?,
                    head_hash: row.get(5)?,
                    tail_hash: row.get(6)?,
                    roles: row.get(7)?,
                    turn: row.get(8)?,
                })
            },
        )
        .optional()?)
}

/// The complete lines a file gained past its checkpoint, parsed. `consumed` is the bytes they span:
/// through the last newline, or to the file's end when its last line parses (see `complete_end`),
/// so a torn last line stays unread for the next pass.
pub(crate) struct Appended {
    pub(crate) entries: Vec<SessionEntry>,
    pub(crate) consumed: u64,
}

/// `None` when the checkpoint does not describe the file any more: it has no offset, the file
/// shrank below it, or its head or tail changed. Such a file is read from byte 0.
pub(crate) fn appended_entries<R: Read + Seek>(
    file: &mut R,
    checkpoint: &Checkpoint,
    size: u64,
) -> anyhow::Result<Option<Appended>> {
    let parsed = u64::try_from(checkpoint.parsed_bytes)?;
    if parsed == 0 || size < parsed {
        return Ok(None);
    }
    let (head, tail) = position_hashes(file, parsed)?;
    if head != checkpoint.head_hash || tail != checkpoint.tail_hash {
        return Ok(None);
    }
    let end = complete_end(file, size)?;
    if end < parsed {
        return Ok(None);
    }
    let consumed = end - parsed;
    file.seek(SeekFrom::Start(parsed))?;
    let mut bytes = Vec::new();
    file.by_ref().take(consumed).read_to_end(&mut bytes)?;
    let entries = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|segment| {
            parse_entry_line(String::from_utf8_lossy(segment).trim_end_matches('\r'))
        })
        .collect();
    Ok(Some(Appended { entries, consumed }))
}

/// The most appended bytes the memo below holds at once. A pass with many grown transcripts keeps the
/// recent small appends and drops the oldest entries when over the cap; one parse larger than this is
/// not kept.
const APPENDED_MEMO_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The parse of one appended range, kept for the second reader of the same bytes in one archive pass. Both
/// readers check the same checkpoint offset and head and tail hashes, and a file of the same length and mtime
/// holds the same bytes, so an entry answers only with what those bytes parsed to. A file that changed
/// between the two readers differs in mtime or size and is read again.
struct CachedAppended {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    parsed_bytes: u64,
    head_hash: String,
    tail_hash: String,
    consumed: u64,
    appended: Arc<Appended>,
}

/// The kept parses, oldest first.
static APPENDED_CACHE: Mutex<Vec<CachedAppended>> = Mutex::new(Vec::new());

/// `appended_entries`, shared by the two readers of one archive pass. A hit on the memo returns the
/// entries without reading `file`, with `reused` true, and removes the entry. A miss parses as
/// `appended_entries` does and keeps the parse, up to `APPENDED_MEMO_MAX_BYTES` in total, for the next
/// reader. A file without a readable mtime is never kept. `None` means what `appended_entries`' `None`
/// means.
pub(crate) fn appended_entries_shared(
    mut file: &mut dyn ReadSeek,
    path: &Path,
    checkpoint: &Checkpoint,
    size: u64,
) -> anyhow::Result<Option<(Arc<Appended>, bool)>> {
    let parsed_bytes = u64::try_from(checkpoint.parsed_bytes)?;
    let modified = fs::metadata(path).ok().and_then(|meta| meta.modified().ok());
    // The archive walk canonicalizes its session root while the metrics walk keeps the given spelling,
    // so the two readers can name one file by `/tmp/...` and `/private/tmp/...`; the key is the
    // canonical path so both spellings share an entry.
    let key_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let reused = {
        let mut cache = APPENDED_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let at = cache.iter().position(|hit| {
            hit.path == key_path
                && hit.modified == modified
                && hit.size == size
                && hit.parsed_bytes == parsed_bytes
                && hit.head_hash == checkpoint.head_hash
                && hit.tail_hash == checkpoint.tail_hash
        });
        at.map(|index| cache.remove(index))
    };
    if let Some(cached) = reused {
        return Ok(Some((cached.appended, true)));
    }
    let Some(appended) = appended_entries(&mut file, checkpoint, size)? else {
        return Ok(None);
    };
    let appended = Arc::new(appended);
    if modified.is_some() && appended.consumed > 0 && appended.consumed <= APPENDED_MEMO_MAX_BYTES {
        let mut cache = APPENDED_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut held: u64 = cache.iter().map(|entry| entry.consumed).sum();
        while held + appended.consumed > APPENDED_MEMO_MAX_BYTES && !cache.is_empty() {
            held -= cache.remove(0).consumed;
        }
        cache.push(CachedAppended {
            path: key_path,
            modified,
            size,
            parsed_bytes,
            head_hash: checkpoint.head_hash.clone(),
            tail_hash: checkpoint.tail_hash.clone(),
            consumed: appended.consumed,
            appended: Arc::clone(&appended),
        });
    }
    Ok(Some((appended, false)))
}

/// The name the newest `session_info` among `entries` sets: `Some(Some(name))` for a name,
/// `Some(None)` when that entry is blank, and `None` when no entry is one. The rule is
/// `SessionManager::session_name`'s.
pub(super) fn renamed(entries: &[SessionEntry]) -> Option<Option<String>> {
    entries.iter().rev().find_map(|entry| match entry {
        SessionEntry::SessionInfo(info) => Some(
            info.name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        ),
        _ => None,
    })
}

/// A session file's name without its extension: the name a file with no session name gets.
pub(super) fn stem_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A transcript a reader can seek: the plain file, or a compressed one decoded in memory.
pub(crate) trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// Opens the transcript at `path` for a reader, plain or `.jsonl.zst`, with the length of its
/// decoded bytes: the offsets a checkpoint stores are positions in those bytes.
pub(crate) fn open_transcript(path: &Path) -> anyhow::Result<(Box<dyn ReadSeek>, u64)> {
    if path.extension().is_some_and(|ext| ext == "zst") {
        let bytes = read_transcript(path)?;
        let len = bytes.len() as u64;
        return Ok((Box::new(std::io::Cursor::new(bytes)), len));
    }
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    Ok((Box::new(file), len))
}

/// The hex SHA-256 of the `len` bytes of `file` that start at `start`.
fn window_hash<R: Read + Seek>(file: &mut R, start: u64, len: u64) -> anyhow::Result<String> {
    file.seek(SeekFrom::Start(start))?;
    let mut window = Vec::new();
    file.by_ref().take(len).read_to_end(&mut window)?;
    Ok(Sha256::digest(&window)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The head and tail hashes a checkpoint at `parsed_bytes` stores: the first `min(parsed_bytes,
/// HEAD_BYTES)` bytes, and the same number of bytes that end at `parsed_bytes`.
pub(crate) fn position_hashes<R: Read + Seek>(
    file: &mut R,
    parsed_bytes: u64,
) -> anyhow::Result<(String, String)> {
    let window = parsed_bytes.min(HEAD_BYTES);
    Ok((
        window_hash(file, 0, window)?,
        window_hash(file, parsed_bytes - window, window)?,
    ))
}

/// The checkpoint a full read of a file of `size` bytes and `mtime_ms` leaves: the offset
/// `complete_end` gives, and the head and tail hashes over it. `None` when the file's size or mtime
/// moved while it was read, so the next pass reads it from byte 0.
pub(crate) fn checkpoint_position(
    path: &Path,
    mtime_ms: i64,
    size: i64,
) -> anyhow::Result<Option<(i64, String, String)>> {
    let meta = fs::metadata(path)?;
    if i64::try_from(meta.len())? != size || modified_ms(&meta) != mtime_ms {
        return Ok(None);
    }
    let mut file = fs::File::open(path)?;
    let parsed = complete_end(&mut file, u64::try_from(size)?)?;
    let (head, tail) = position_hashes(&mut file, parsed)?;
    Ok(Some((i64::try_from(parsed)?, head, tail)))
}

/// The offset a read of the first `size` bytes consumes: past the last newline, or `size` when the
/// bytes after that newline parse as a complete entry, which a full read keeps. A torn last line
/// stays unread until its newline arrives.
pub(crate) fn complete_end<R: Read + Seek>(file: &mut R, size: u64) -> anyhow::Result<u64> {
    let newline_end = last_newline_end(file, size)?;
    if newline_end == size {
        return Ok(size);
    }
    file.seek(SeekFrom::Start(newline_end))?;
    let mut trailing = Vec::new();
    file.by_ref()
        .take(size - newline_end)
        .read_to_end(&mut trailing)?;
    let complete =
        parse_entry_line(String::from_utf8_lossy(&trailing).trim_end_matches('\r')).is_some();
    Ok(if complete { size } else { newline_end })
}

/// The offset just past the last newline among the first `size` bytes, 0 when there is none. Scans
/// back from `size` one `SCAN_CHUNK` at a time.
fn last_newline_end<R: Read + Seek>(file: &mut R, size: u64) -> anyhow::Result<u64> {
    let mut chunk = vec![0u8; SCAN_CHUNK];
    let mut end = size;
    while end > 0 {
        let start = end.saturating_sub(SCAN_CHUNK as u64);
        let len = usize::try_from(end - start)?;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk[..len])?;
        if let Some(at) = chunk[..len].iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + at as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

// Older checkpoints skipped the batch's input heads, so re-read their receipts once.
const LANDING_HEADS_REVISION: &str = "batch-heads-v1";

/// Copies the landing record (`landings.tsv`, no header) into `landing_log`: the first four fields
/// (`time`, `unit`, `sha`, `duration`) and field 11 (`gated_sha`) when present. For a batch, field 7
/// records the exact input heads; field 18 lists lanes, which may later report a different head.
/// A row already held is ignored, a line with fewer than four fields is skipped, and a missing file
/// holds nothing.
pub(crate) fn archive_landing_log(conn: &Connection, file: &Path) -> anyhow::Result<usize> {
    let mut handle = match fs::File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let size = handle.metadata()?.len();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let current: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM tsv_checkpoint WHERE path = ?1 AND header_hash = ?2)",
        params![file.to_string_lossy(), LANDING_HEADS_REVISION],
        |row| row.get(0),
    )?;
    let offset = if current { tsv_offset(&tx, &mut handle, file, size, false)? } else { 0 };
    let mut past = Vec::new();
    handle.seek(SeekFrom::Start(offset))?;
    handle.by_ref().take(size - offset).read_to_end(&mut past)?;
    let text = String::from_utf8_lossy(&past);
    let complete = complete_len(&text);
    let mut added = 0;
    for line in text[..complete].lines() {
        let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
        let [ts, unit, sha, duration, ..] = fields[..] else {
            continue;
        };
        let gated = fields.get(10).copied().filter(|s| !s.is_empty());
        added += tx.execute(
            "INSERT OR IGNORE INTO landing_log (ts, unit, sha, duration, gated_sha) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ts, unit, sha, duration, gated],
        )?;
        for ready in batch_ready_heads(fields.get(6).copied().unwrap_or_default()) {
            tx.execute(
                "INSERT OR IGNORE INTO landing_batch_head (ready_sha, ts, unit, sha) VALUES (lower(?1), ?2, ?3, ?4)",
                params![ready, ts, unit, sha],
            )?;
        }
    }
    let new_offset = offset + complete as u64;
    write_tsv_checkpoint(&tx, file, &mut handle, new_offset, LANDING_HEADS_REVISION)?;
    tx.commit()?;
    Ok(added)
}

/// The batch lander lists only merged inputs in `review_text` (`tools/land-batch.sh`). A review
/// was optional; it's the input sha, not the verdict, that the landing receipt proves. Older
/// batches using short tokens don't supply exact heads here and still have the ancestry fallback.
fn batch_ready_heads(review: &str) -> impl Iterator<Item = &str> {
    let batch = review
        .split_once(';')
        .filter(|(tier, _)| tier.starts_with("tier "))
        .and_then(|(_, rest)| rest.trim_start().strip_prefix("batch review-gate:"));
    batch.into_iter().flat_map(|batch| batch.split(';')).filter_map(|clause| {
        let (label, heads) = clause.trim().split_once(" head(s):")?;
        let (kind, count) = label.rsplit_once(' ')?;
        if !matches!(kind, "PASS" | "playbook level none" | "review off (no PASS)") {
            return None;
        }
        let heads = heads.split_whitespace();
        if heads.clone().count() != count.parse::<usize>().ok()? ||
            !heads.clone().all(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return None;
        }
        Some(heads)
    }).flatten()
}

/// How much of a file's head and tail a `tsv_checkpoint`'s hashes cover.
const TSV_HASH_WINDOW: u64 = 4 * 1024;

struct TsvCheckpoint {
    parsed_bytes: i64,
    head_hash: String,
    tail_hash: String,
    header_hash: String,
}

/// The checkpoint's offset, trusted only when the file still holds the bytes it covered: its size
/// reaches `parsed_bytes`, the hashes of the first window and of the window ending at `parsed_bytes`
/// still match, and - for `capacity.tsv` - the header line's hash does too. Anything else (no row,
/// a shortened or rotated file, a header change) restarts the import at 0, which the `INSERT OR
/// IGNORE` / `INSERT OR REPLACE` statements make safe. The hashes are `DefaultHasher` (SipHash),
/// in-process only: they are never persisted across versions, and a mismatch only falls back to a
/// full import. The checkpoint is read and written only inside the same `Immediate` transaction as
/// that file's inserts, so a crash rolls both back together.
pub(crate) fn tsv_offset(
    conn: &Connection,
    file: &mut fs::File,
    path: &Path,
    size: u64,
    check_header: bool,
) -> anyhow::Result<u64> {
    let checkpoint: Option<TsvCheckpoint> = conn
        .query_row(
            "SELECT parsed_bytes, head_hash, tail_hash, header_hash FROM tsv_checkpoint WHERE path = ?1",
            params![path.to_string_lossy().into_owned()],
            |row| {
                Ok(TsvCheckpoint {
                    parsed_bytes: row.get(0)?,
                    head_hash: row.get(1)?,
                    tail_hash: row.get(2)?,
                    header_hash: row.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(checkpoint) = checkpoint else {
        return Ok(0);
    };
    let Ok(parsed) = u64::try_from(checkpoint.parsed_bytes) else {
        return Ok(0);
    };
    if parsed == 0 || size < parsed {
        return Ok(0);
    }
    let (head, tail) = tsv_position_hashes(file, parsed)?;
    if head != checkpoint.head_hash || tail != checkpoint.tail_hash {
        return Ok(0);
    }
    if check_header {
        let header = tsv_header_line(file, size)?;
        if tsv_hash(header.as_deref().unwrap_or_default().as_bytes()) != checkpoint.header_hash {
            return Ok(0);
        }
    }
    Ok(parsed)
}

/// The offset past the last complete line of `text`: through its last newline, so a torn final
/// line (no trailing newline yet) stays unread and the offset does not advance past it.
pub(crate) fn complete_len(text: &str) -> usize {
    text.rfind('\n').map_or(0, |at| at + 1)
}

/// `DefaultHasher` (SipHash) of `bytes` as hex. In-process only; never persisted across versions:
/// a mismatch only falls back to a full import.
pub(crate) fn tsv_hash(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The head and tail hashes a checkpoint at `parsed_bytes` stores over `file`: the first
/// `min(parsed_bytes, TSV_HASH_WINDOW)` bytes, and the same number of bytes ending at `parsed_bytes`.
pub(crate) fn tsv_position_hashes(file: &mut fs::File, parsed_bytes: u64) -> anyhow::Result<(String, String)> {
    let window = parsed_bytes.min(TSV_HASH_WINDOW);
    let read_window = |file: &mut fs::File, start: u64| -> anyhow::Result<String> {
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.by_ref().take(window).read_to_end(&mut bytes)?;
        Ok(tsv_hash(&bytes))
    };
    Ok((
        read_window(file, 0)?,
        read_window(file, parsed_bytes - window)?,
    ))
}

/// The header line of `file` (without its newline): the first non-blank line, or `None` when the
/// file holds none. Read in chunks until that line is whole, so a long file is not read whole.
pub(crate) fn tsv_header_line(file: &mut fs::File, size: u64) -> anyhow::Result<Option<String>> {
    if size == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut remaining = size;
    loop {
        let read = file.by_ref().take(remaining).read(&mut chunk)?;
        if read == 0 {
            break;
        }
        remaining -= read as u64;
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer);
        let mut segments = text.split('\n').peekable();
        while let Some(segment) = segments.next() {
            // Every segment but the last ends at a newline; the last is whole only at EOF.
            if segments.peek().is_none() && remaining > 0 {
                break;
            }
            let line = segment.trim_end_matches('\r');
            if !line.trim().is_empty() {
                return Ok(Some(line.to_owned()));
            }
        }
    }
    Ok(None)
}

/// Writes `file`'s checkpoint at `parsed_bytes` (hashes recomputed, plus `header_hash`) in the
/// caller's transaction, so the checkpoint and the inserts land or roll back together.
pub(crate) fn write_tsv_checkpoint(
    tx: &Transaction,
    path: &Path,
    file: &mut fs::File,
    parsed_bytes: u64,
    header_hash: &str,
) -> anyhow::Result<()> {
    let (head, tail) = tsv_position_hashes(file, parsed_bytes)?;
    tx.execute(
        "INSERT OR REPLACE INTO tsv_checkpoint (path, parsed_bytes, head_hash, tail_hash, header_hash) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            path.to_string_lossy().into_owned(),
            i64::try_from(parsed_bytes)?,
            head,
            tail,
            header_hash,
        ],
    )?;
    Ok(())
}

/// Copies the gate's step log (`gate-steps.tsv`, no header: run, branch, sha, step, seconds,
/// result, time, lane, unit) into `gate_step`. A row already held is ignored, a line with fewer than seven fields is
/// skipped. Fields 8-11 (scope, crates, route and an 11th column) are not archived; lane and unit are read from fields
/// 12 and 13 only, which the writer leaves empty on older lines. A seconds cell that is not a number is stored as NULL.
/// A missing file holds nothing.
fn non_empty(cell: &str) -> Option<&str> {
    Some(cell).filter(|cell| !cell.is_empty())
}

pub(crate) fn archive_gate_steps(conn: &Connection, file: &Path) -> anyhow::Result<usize> {
    let mut handle = match fs::File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let size = handle.metadata()?.len();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let offset = tsv_offset(&tx, &mut handle, file, size, false)?;
    let mut past = Vec::new();
    handle.seek(SeekFrom::Start(offset))?;
    handle.by_ref().take(size - offset).read_to_end(&mut past)?;
    let text = String::from_utf8_lossy(&past);
    let complete = complete_len(&text);
    let mut added = 0;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO gate_step (run, branch, sha, step, seconds, result, ts, lane, unit)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for line in text[..complete].lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [run, branch, sha, step, seconds, result, time, ..] = fields[..] else {
                continue;
            };
            if step == "load" {
                continue;
            }
            let (lane, unit) = if fields.len() >= 13 {
                (non_empty(fields[11]), non_empty(fields[12]))
            } else {
                (None, None)
            };
            added += insert.execute(params![
                run,
                branch,
                sha,
                step,
                seconds.trim().parse::<f64>().ok(),
                result,
                time,
                lane,
                unit
            ])?;
        }
    }
    write_tsv_checkpoint(&tx, file, &mut handle, offset + complete as u64, "")?;
    tx.commit()?;
    Ok(added)
}

/// Copies the machine's capacity samples (`capacity.tsv`, a header line naming the columns, then
/// one row per sample) into `capacity_sample`: `ts` is the sample's time, `build` its `build`
/// column (NULL when the file has none) and `row_json` a JSON object of every named column, an empty
/// cell as null. A sample already held is replaced, so a header migration that rewrites old rows
/// reaches the archive. A missing file holds nothing.
pub(crate) fn archive_capacity(conn: &Connection, file: &Path) -> anyhow::Result<usize> {
    let mut handle = match fs::File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let size = handle.metadata()?.len();
    let Some(header_line) = tsv_header_line(&mut handle, size)? else {
        return Ok(0);
    };
    let header: Vec<String> = header_line.split('\t').map(|cell| cell.trim().to_owned()).collect();
    let position = |name: &str| header.iter().position(|column| column.as_str() == name);
    let Some(ts_at) = position("ts") else {
        return Ok(0);
    };
    let build_at = position("build");
    let header_hash = tsv_hash(header_line.as_bytes());
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let offset = tsv_offset(&tx, &mut handle, file, size, true)?;
    let mut past = Vec::new();
    handle.seek(SeekFrom::Start(offset))?;
    handle.by_ref().take(size - offset).read_to_end(&mut past)?;
    let text = String::from_utf8_lossy(&past);
    let complete = complete_len(&text);
    let mut started_at_header = offset == 0;
    let mut written = 0;
    for line in text[..complete].lines().filter(|line| !line.trim().is_empty()) {
        if started_at_header {
            started_at_header = false;
            continue;
        }
        let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
        // The sampler's header migration appends empty cells to the rows it finds short, so a row
        // may run past the header with empty cells only; a row with data past it is not this file's.
        if cells[header.len().min(cells.len())..]
            .iter()
            .any(|cell| !cell.is_empty())
        {
            continue;
        }
        let Some(ts) = cells.get(ts_at).filter(|cell| !cell.is_empty()) else {
            continue;
        };
        let object: serde_json::Map<String, serde_json::Value> = header
            .iter()
            .enumerate()
            .map(|(at, name)| {
                let value = match cells.get(at).filter(|cell| !cell.is_empty()) {
                    Some(cell) => serde_json::Value::String((*cell).to_owned()),
                    None => serde_json::Value::Null,
                };
                (name.clone(), value)
            })
            .collect();
        let build = build_at
            .and_then(|at| cells.get(at))
            .filter(|cell| !cell.is_empty());
        written += tx.execute(
            "INSERT OR REPLACE INTO capacity_sample (ts, build, row_json) VALUES (?1, ?2, ?3)",
            params![ts, build, serde_json::Value::Object(object).to_string()],
        )?;
    }
    write_tsv_checkpoint(&tx, file, &mut handle, offset + complete as u64, &header_hash)?;
    tx.commit()?;
    Ok(written)
}
