//! Reading a session file: `parse_file` splits the file into lines, parses a large body on worker
//! threads, and records each line it skips as a tombstone.

use super::legacy_migrate::pi_migration_due;
use super::*;
use crate::session::store_caps::{COMPRESSED_SUFFIX, read_transcript};
use std::io::{self, BufRead as _, BufReader, Read as _};
use std::os::unix::fs::FileExt as _;

/// Parses full entries for callers that need their bodies.
pub(super) fn parse_file(
    path: &Path,
    lenient: bool,
    rewrite: bool,
    leased: bool,
) -> Result<ParsedFile> {
    parse_file_as(path, lenient, rewrite, leased, |entry, span, _| {
        Some((entry, span))
    })
}

/// Migrates a pi session file older than version 3 to version 3, so the caller parses the
/// migrated bytes; a file already at the current version comes back unchanged. Pi's
/// `migrateToCurrentVersion` runs the same steps in memory on every load
/// (the reference implementation's `packages/coding-agent/src/session/session-migrations.ts:63-74`) and leaves the
/// rewrite to the next persist (`session-manager.ts:2444`); Frank rewrites the file on the open
/// paths the resume flow uses and parses the rewritten bytes.
/// `lenient` skips foreign preamble lines before the header; strict parsing fails on them.
/// `leased` says the caller already holds the write lease on `path`.
/// A plain file no migration applies to is parsed as a stream (`parse_plain`); the rest are read
/// whole. `map` runs on each parsed entry in the worker that parsed its line, before that worker
/// reads the next line, so a caller that keeps less than the entry drops its body with the line.
fn parse_file_as<T: Send, F>(
    path: &Path,
    lenient: bool,
    rewrite: bool,
    leased: bool,
    map: F,
) -> Result<ParsedFile<T>>
where
    F: Fn(SessionEntry, Option<Span>, &mut ModelPool) -> Option<T> + Sync,
{
    // A FIFO, socket or device blocks the read until a writer appears, holding the serve task.
    if fs::metadata(path).is_ok_and(|meta| !meta.is_file()) {
        bail!("session path {} is not a regular file", path.display());
    }
    // A compressed transcript is never rewritten in place, and its bytes are not the file's
    // content, so no span locates into it.
    let compressed = path.to_string_lossy().ends_with(COMPRESSED_SUFFIX);
    if !compressed && let Some(parsed) = parse_plain(path, lenient, &map)? {
        return Ok(parsed);
    }
    let bytes = read_transcript(path)
        .with_context(|| format!("reading session file {}", path.display()))?;
    // `on_disk` says whether `bytes` is the file's content, which is what a span locates.
    let (bytes, on_disk) = match migrate_pi_session_lines(&bytes)? {
        Some(migrated) if rewrite && !compressed => {
            // The rewrite must not interleave with the session's own appends, so it runs under
            // the write lease on a fresh read: a file another open has already migrated is
            // parsed as it now lies, and nothing is written twice. A lease that cannot be taken
            // belongs to the session writing the file right now; its current bytes parse with
            // the migration in memory and the rewrite waits for a later open.
            let lease = if leased {
                Ok(None)
            } else {
                SessionManager::acquire_write_lease(path).map(Some)
            };
            match lease {
                Ok(_lease) => {
                    let fresh = read_transcript(path)
                        .with_context(|| format!("reading session file {}", path.display()))?;
                    match migrate_pi_session_lines(&fresh)? {
                        Some(rewritten) => {
                            frank_fs::durable_write::durable_write_private(path, &rewritten)
                                .with_context(|| {
                                    format!("migrating session file {}", path.display())
                                })?;
                            (rewritten, true)
                        }
                        None => (fresh, true),
                    }
                }
                Err(_) => (migrated, false),
            }
        }
        Some(migrated) => (migrated, false),
        None => (bytes, !compressed),
    };
    let mut header = None;
    // The header is the first non-blank line, so it is found sequentially; `body_index` and
    // `body_offset` locate the first line after it.
    let mut body_index = 0usize;
    let mut body_offset = 0usize;
    for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
        body_index += 1;
        body_offset += segment.len();
        let line = String::from_utf8_lossy(segment);
        if let Some(found) = header_candidate(line.trim_end_matches(['\n', '\r']), lenient, path)? {
            header = Some(found);
            break;
        }
    }
    let header = header.with_context(|| format!("not a session file: {}", path.display()))?;
    check_version(&header, path)?;
    // Offsets are counted over the bytes, not over a lossy decode: a line with invalid UTF-8
    // decodes to replacement characters and would push every later offset past its real position.
    let body = &bytes[body_offset..];
    let workers = parse_workers(bytes.len() as u64);
    let map = &map;
    let parsed: Vec<(usize, Vec<LineParse<T>>)> = if workers == 1 {
        vec![(
            body_index,
            parse_body_lines(body, body_offset as u64, on_disk, map),
        )]
    } else {
        // Each chunk ends just after a `\n`: a line cut between two workers would parse as two
        // torn halves, so no line may span a chunk boundary.
        let mut jobs = Vec::new();
        let mut index = body_index;
        let mut offset = body_offset as u64;
        for chunk in split_at_newlines(body, workers) {
            jobs.push((chunk, index, offset));
            index += chunk.iter().filter(|byte| **byte == b'\n').count();
            offset += chunk.len() as u64;
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(chunk, index, offset)| {
                    scope.spawn(move || (index, parse_body_lines(chunk, offset, on_disk, map)))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        })
    };
    let terminated = bytes.ends_with(b"\n");
    // Nothing borrows the file buffer past the join: each torn line's raw text came from its
    // worker, so the merge below frees the buffer before it builds the entries.
    drop(bytes);
    Ok(assemble_file(header, parsed, terminated))
}

/// The parsed file from its body parts, in file order. A part pairs its lines with the number of
/// segments before it in the file. A torn line numbers its segments from its part's first one, so
/// its file line is that number plus the pairing. Each entry is already mapped by its worker.
fn assemble_file<T>(
    header: SessionHeader,
    parts: Vec<(usize, Vec<LineParse<T>>)>,
    terminated: bool,
) -> ParsedFile<T> {
    let line_count: usize = parts.iter().map(|(_, lines)| lines.len()).sum();
    let mut entries = Vec::with_capacity(line_count);
    let mut tombstones = Vec::new();
    let mut torn_at = None;
    for (base, lines) in parts {
        for line in lines {
            match line {
                LineParse::Entry(entry) => entries.push(entry),
                LineParse::Torn {
                    line: number,
                    start,
                    len,
                    terminated,
                    raw,
                } => {
                    let reason = if terminated {
                        "line does not parse as a session entry"
                    } else {
                        torn_at = Some(start);
                        "torn last line"
                    };
                    tombstones.push(Tombstone {
                        line: base + number,
                        bytes: len,
                        reason: reason.to_owned(),
                        start,
                        may_rewind: raw
                            .as_deref()
                            .is_none_or(crate::session::rewind::may_hold_rewind),
                        raw: raw.filter(|_| terminated),
                        cut: false,
                    });
                }
            }
        }
    }
    ParsedFile {
        header,
        entries,
        tombstones,
        torn_at,
        terminated,
    }
}

/// Parses a plain transcript without holding its bytes: the header is read a line at a time, the
/// body is cut into one byte range per worker, and each worker reads its own range and parses it
/// line by line. Every read goes through the one handle opened here, so a rename of `path` during
/// the parse cannot pair one file's header with another file's body. The length read at the open
/// only places the cuts: another process may write the file during the parse, so the last range
/// runs to wherever the file ends when it is read, as a whole read would. `None` when the file
/// cannot be opened or stat'd, is empty, or is a pi file a migration applies to; `parse_file`'s
/// whole-buffer path then reads it.
fn parse_plain<T: Send, F>(path: &Path, lenient: bool, map: &F) -> Result<Option<ParsedFile<T>>>
where
    F: Fn(SessionEntry, Option<Span>, &mut ModelPool) -> Option<T> + Sync,
{
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    let Ok(meta) = file.metadata() else {
        return Ok(None);
    };
    let len = meta.len();
    if len == 0 {
        return Ok(None);
    }
    let Some(scan) = scan_header(&file, len, lenient, path)? else {
        return Ok(None);
    };
    check_version(&scan.header, path)?;
    let workers = parse_workers(len);
    let mut ranges: Vec<(u64, Option<u64>)> =
        split_body(&file, path, scan.body_start, len, workers)?
            .into_iter()
            .map(|(start, end)| (start, Some(end)))
            .collect();
    match ranges.last_mut() {
        Some((_, end)) => *end = None,
        None => ranges.push((scan.body_start, None)),
    }
    let parsed: Vec<(Vec<LineParse<T>>, usize, Option<bool>)> = if workers == 1 {
        ranges
            .iter()
            .map(|&(start, end)| parse_range(path, &file, start, end, map))
            .collect::<Result<Vec<_>>>()?
    } else {
        let file = &file;
        std::thread::scope(|scope| {
            let handles: Vec<_> = ranges
                .iter()
                .map(|&(start, end)| scope.spawn(move || parse_range(path, file, start, end, map)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect::<Result<Vec<_>>>()
        })?
    };
    // The last segment read, the header's when no body follows, holds the file's last byte.
    let mut terminated = scan.terminated;
    let mut base = scan.segments;
    let mut parts = Vec::with_capacity(parsed.len());
    for (lines, segments, last_terminated) in parsed {
        parts.push((base, lines));
        base += segments;
        terminated = last_terminated.unwrap_or(terminated);
    }
    Ok(Some(assemble_file(scan.header, parts, terminated)))
}

/// Reads bytes `[pos, end)` of `file` with positional reads. A positional read moves no cursor, so
/// the header scan and every worker can read through one shared handle, each over its own range.
/// A read is clamped to `end`, so a range ends there even when the file runs on past it. With no
/// `end` the range runs to the end of the file as it is at each read.
struct RangeReader<'a> {
    file: &'a File,
    pos: u64,
    end: Option<u64>,
}

impl<'a> RangeReader<'a> {
    fn new(file: &'a File, start: u64, end: Option<u64>) -> Self {
        Self {
            file,
            pos: start,
            end,
        }
    }
}

impl io::Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.end.map_or(usize::MAX, |end| {
            usize::try_from(end.saturating_sub(self.pos)).unwrap_or(usize::MAX)
        });
        let want = buf.len().min(left);
        if want == 0 {
            return Ok(0);
        }
        let read = self.file.read_at(&mut buf[..want], self.pos)?;
        self.pos += read as u64;
        Ok(read)
    }
}

/// Where a plain session file's header is, found by reading its first lines.
struct HeaderScan {
    header: SessionHeader,
    /// Segments up to and including the header; the body's first segment is the next one.
    segments: usize,
    /// Byte offset of the body's first segment.
    body_start: u64,
    /// Whether the header's segment ends in a newline.
    terminated: bool,
}

/// Reads the first lines of the file of `len` bytes at `file` until the header. `None` when a pi
/// migration applies: `pi_migration_due` runs on the first line that is not blank by ASCII
/// trimming, as `migrate_pi_session_lines` runs it. That line is no later than the header, so the
/// check runs before the header is read.
fn scan_header(file: &File, len: u64, lenient: bool, path: &Path) -> Result<Option<HeaderScan>> {
    let mut reader = BufReader::new(RangeReader::new(file, 0, Some(len)));
    let mut segment = Vec::new();
    let mut segments = 0usize;
    let mut body_start = 0u64;
    let mut migration_checked = false;
    loop {
        segment.clear();
        let read = reader
            .read_until(b'\n', &mut segment)
            .map_err(|error| read_error(path, error))?;
        if read == 0 {
            break;
        }
        segments += 1;
        body_start += read as u64;
        if !migration_checked && !segment.trim_ascii().is_empty() {
            migration_checked = true;
            if pi_migration_due(&segment).is_some() {
                return Ok(None);
            }
        }
        let line = String::from_utf8_lossy(&segment);
        if let Some(header) = header_candidate(line.trim_end_matches(['\n', '\r']), lenient, path)?
        {
            return Ok(Some(HeaderScan {
                header,
                segments,
                body_start,
                terminated: segment.ends_with(b"\n"),
            }));
        }
    }
    bail!("not a session file: {}", path.display())
}

/// The header a line holds, when the header search stops on that line. `Ok(None)` for a line the
/// search skips: a blank line, or under `lenient` a foreign preamble line.
fn header_candidate(line: &str, lenient: bool, path: &Path) -> Result<Option<SessionHeader>> {
    if line.trim().is_empty() || (lenient && is_foreign_preamble(line)) {
        return Ok(None);
    }
    serde_json::from_str::<SessionHeader>(line)
        .ok()
        .filter(|header| header.kind == "session")
        .map(Some)
        .with_context(|| format!("not a session file: {}", path.display()))
}

/// Refuses a header at any version but the one Frank reads.
fn check_version(header: &SessionHeader, path: &Path) -> Result<()> {
    if header.version == Some(CURRENT_SESSION_VERSION) {
        return Ok(());
    }
    let version = header.version.map_or_else(
        || "no version".to_owned(),
        |version| format!("version {version}"),
    );
    bail!(
        "session file {} has {version}; Frank reads version {CURRENT_SESSION_VERSION}",
        path.display()
    )
}

/// The threads a session file of `len` bytes parses on: one below `session.parseMinBytes`, else
/// the available parallelism, capped at `session.parseMaxWorkers`.
fn parse_workers(len: u64) -> usize {
    let (parallel_min_bytes, max_workers) = frank_settings::session::parse_limits();
    if len < parallel_min_bytes as u64 {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, |workers| workers.get())
            .min(max_workers.get())
    }
}

/// Cuts the body of `file`, which is opened at `path`, bytes `[start, len)`, into at most `parts`
/// ranges, each ending just after a `\n` or at `len`, so no line spans two ranges. The cut rule is
/// `split_at_newlines`': `target` is the body split evenly, and each cut falls at the first
/// newline at or after `target` bytes past the previous cut.
fn split_body(
    file: &File,
    path: &Path,
    start: u64,
    len: u64,
    parts: usize,
) -> Result<Vec<(u64, u64)>> {
    let target = (len - start).div_ceil(parts as u64);
    let mut ranges = Vec::new();
    let mut from = start;
    while from < len {
        let cut =
            line_end_from(file, from + target, len).map_err(|error| read_error(path, error))?;
        ranges.push((from, cut));
        from = cut;
    }
    Ok(ranges)
}

/// The offset just past the first `\n` at or after `at`, or `len` when no newline lies before
/// `len`. It reads the file only up to that newline, a buffer at a time, so a long line costs no
/// memory.
fn line_end_from(file: &File, at: u64, len: u64) -> io::Result<u64> {
    if at >= len {
        return Ok(len);
    }
    let mut reader = BufReader::new(RangeReader::new(file, at, Some(len)));
    let mut scanned = 0u64;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(len);
        }
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            return Ok(at + scanned + newline as u64 + 1);
        }
        let read = buffer.len();
        reader.consume(read);
        scanned += read as u64;
    }
}

/// Parses the lines of `file`, which is opened at `path`, from byte `start` to byte `end`, or to the
/// end of the file with no `end`: a range that begins at a line start and ends after a `\n` or at
/// the body's end. Lines are numbered from the range's first segment. Returns the lines, the number
/// of segments in the range, blank ones included, and whether the last segment ends in a newline,
/// `None` when the range held no bytes.
fn parse_range<T, F>(
    path: &Path,
    file: &File,
    start: u64,
    end: Option<u64>,
    map: &F,
) -> Result<(Vec<LineParse<T>>, usize, Option<bool>)>
where
    F: Fn(SessionEntry, Option<Span>, &mut ModelPool) -> Option<T>,
{
    let mut reader = BufReader::new(RangeReader::new(file, start, end));
    let mut models = ModelPool::new();
    let mut lines = Vec::new();
    let mut segment = Vec::new();
    let mut offset = start;
    let mut segments = 0usize;
    let mut last_terminated = None;
    // A segment with no newline ran into the end, so it is the last one. Another read could find
    // bytes appended since, and would take the rest of that line for a line of its own.
    while last_terminated != Some(false) {
        segment.clear();
        let read = reader
            .read_until(b'\n', &mut segment)
            .map_err(|error| read_error(path, error))?;
        if read == 0 {
            break;
        }
        segments += 1;
        lines.extend(parse_segment(
            &segment,
            offset,
            segments,
            true,
            map,
            &mut models,
        ));
        offset += read as u64;
        last_terminated = Some(segment.ends_with(b"\n"));
    }
    Ok((lines, segments, last_terminated))
}

/// A failed read of the session file at `path`, with the context the whole-buffer read gives it.
fn read_error(path: &Path, error: io::Error) -> anyhow::Error {
    anyhow::Error::new(error)
        .context(format!("read {}", path.display()))
        .context(format!("reading session file {}", path.display()))
}

/// The span of a parsed line: its `len` less the newline, when it has one.
fn line_span(start: u64, len: u64, terminated: bool, seq_digits: u8) -> Span {
    Span {
        offset: start,
        len: len - u64::from(terminated),
        seq_digits,
    }
}

/// A non-blank body line as its worker mapped it: the entry the caller kept, or a torn line.
/// `len` is the whole segment, newline included.
enum LineParse<T> {
    Entry(T),
    Torn {
        line: usize,
        start: u64,
        len: u64,
        terminated: bool,
        raw: Option<String>,
    },
}

/// Parses one segment, a line with its newline when it has one, which begins at byte `start` of the
/// file and is line `number` of the unit it belongs to. `None` for a blank line and for an entry
/// `map` drops. The entry's span locates its line in the file when `on_disk`.
fn parse_segment<T, F>(
    segment: &[u8],
    start: u64,
    number: usize,
    on_disk: bool,
    map: &F,
    models: &mut ModelPool,
) -> Option<LineParse<T>>
where
    F: Fn(SessionEntry, Option<Span>, &mut ModelPool) -> Option<T>,
{
    let len = segment.len() as u64;
    let terminated = segment.ends_with(b"\n");
    // Decoded once and kept untrimmed: a torn line uses this decode as its raw text, newline
    // included, so the segment is never decoded a second time.
    let decoded = String::from_utf8_lossy(segment);
    let text = decoded.trim_end_matches(['\n', '\r']);
    if text.trim().is_empty() {
        return None;
    }
    Some(match parse_entry(text) {
        Ok(entry) => {
            // Read the tail from the span's text: the segment without its newline.
            let seq_digits =
                super::sink::seq_digits(decoded.strip_suffix('\n').unwrap_or(&*decoded));
            let span = on_disk.then(|| line_span(start, len, terminated, seq_digits));
            LineParse::Entry(map(entry, span, models)?)
        }
        Err(_) => LineParse::Torn {
            line: number,
            start,
            len,
            terminated,
            raw: Some(decoded.into_owned()),
        },
    })
}

/// Parses the whole lines of `chunk`, which begins at byte `offset` of the file. Lines are numbered
/// from 1 within the chunk; the caller adds the segments that precede the chunk. The chunk's worker
/// owns one model pool, so the replies it parses share their models.
fn parse_body_lines<T, F>(
    chunk: &[u8],
    mut offset: u64,
    on_disk: bool,
    map: &F,
) -> Vec<LineParse<T>>
where
    F: Fn(SessionEntry, Option<Span>, &mut ModelPool) -> Option<T>,
{
    let mut models = ModelPool::new();
    let mut lines = Vec::new();
    for (at, segment) in chunk.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let start = offset;
        offset += segment.len() as u64;
        lines.extend(parse_segment(
            segment,
            start,
            at + 1,
            on_disk,
            map,
            &mut models,
        ));
    }
    lines
}

/// Splits `bytes` into at most `parts` contiguous chunks, each ending just after a `\n` except
/// possibly the last.
fn split_at_newlines(bytes: &[u8], parts: usize) -> Vec<&[u8]> {
    let target = bytes.len().div_ceil(parts);
    let mut chunks = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let cut = rest
            .get(target..)
            .and_then(|tail| tail.iter().position(|byte| *byte == b'\n'))
            .map_or(rest.len(), |at| target + at + 1);
        let (chunk, tail) = rest.split_at(cut);
        chunks.push(chunk);
        rest = tail;
    }
    chunks
}

/// A transcript as the session listing reads it: its header, its entries in file order, and how far
/// a later read of the same file may start: just past the last whole line read. `end` is `None`
/// when a later read must take the whole file again: it is compressed, holds no line after its
/// header, or its last line parsed with no newline.
pub(crate) struct Listed {
    pub(crate) header: SessionHeader,
    pub(crate) entries: Vec<SessionEntry>,
    pub(crate) end: Option<u64>,
}

/// Reads the whole transcript at `path` for the listing, as `SessionManager::open_read_only` does.
pub(crate) fn read_listed(path: &Path) -> Result<Listed> {
    if PENDING.load(Ordering::Acquire) > 0 && TranscriptWriter::global().has_queued(path) {
        TranscriptWriter::global().sync();
    }
    let parsed = parse_file(path, false, true, false)?;
    let end = if parsed.terminated {
        let entries = parsed
            .entries
            .iter()
            .filter_map(|(_, span)| span.map(|span| span.offset + span.len + 1));
        let torn = parsed
            .tombstones
            .iter()
            .map(|tombstone| tombstone.start + tombstone.bytes);
        // A compressed transcript has no spans.
        entries.max().map(|end| torn.fold(end, u64::max))
    } else {
        parsed.torn_at
    };
    let entries = parsed
        .entries
        .into_iter()
        .map(|(entry, _)| entry)
        .filter(|entry| !SessionManager::is_session_marker(entry))
        .collect();
    Ok(Listed {
        header: parsed.header,
        entries,
        end,
    })
}

/// The entries of the whole lines of `file` from byte `from`, a line start, and the offset just
/// past the last of those lines. A line still being written is left for a later read. Nothing is
/// repaired.
pub(crate) fn read_appended(file: &File, from: u64) -> io::Result<(Vec<SessionEntry>, u64)> {
    let mut reader = BufReader::new(RangeReader::new(file, from, None));
    let mut segment = Vec::new();
    let mut entries = Vec::new();
    let mut end = from;
    let mut models = ModelPool::new();
    let keep = |entry: SessionEntry, _: Option<Span>, _: &mut ModelPool| {
        (!SessionManager::is_session_marker(&entry)).then_some(entry)
    };
    loop {
        segment.clear();
        let read = reader.read_until(b'\n', &mut segment)?;
        if segment.last() != Some(&b'\n') {
            return Ok((entries, end));
        }
        if let Some(LineParse::Entry(entry)) =
            parse_segment(&segment, end, 1, false, &keep, &mut models)
        {
            entries.push(entry);
        }
        end += read as u64;
    }
}

/// Loads a session file. A line that is blank or does not parse as an entry is skipped and
/// recorded as a tombstone, so a torn last line costs only that entry. A last line that is still
/// torn at the repair is cut off so the next append starts clean. A final line with no newline
/// that does parse gets one, so the next append does not fuse with it. A mid-file `session` line
/// is dropped, as pi's `_buildIndex` drops it, so it cannot become the leaf.
///
/// Each line is parsed once. The `seq` field a file carries is the entry's 1-based position, which
/// the loader has anyway, so the next sequence number comes from the entry count and the field is
/// never read back: reading it cost a second full parse of every line per open (an earlier issue), and
/// the reference implementation and old Frank all read the ordinal from the entry they already parsed or from its
/// position (pi `session-manager.ts:1108-1123@746d995`, old Frank `frank_session/src/store.rs:630`).
type LoadedFile = (SessionHeader, Vec<Slot>, Vec<Tombstone>);

/// The slot a parsed line becomes in a load, built in the worker that parsed the line. A session
/// marker is no slot: a load drops it.
fn slot_from_line(entry: SessionEntry, span: Option<Span>, models: &mut ModelPool) -> Option<Slot> {
    if SessionManager::is_session_marker(&entry) {
        None
    } else {
        Some(Slot::new(entry, span, models))
    }
}

pub(super) fn load_file(path: &Path, leased: bool) -> Result<LoadedFile> {
    let mut parsed = parse_file_as(path, false, true, leased, slot_from_line)?;
    let cut = repair_end(path, parsed.torn_at, parsed.terminated)?;
    for tombstone in &mut parsed.tombstones {
        tombstone.cut = cut && parsed.torn_at == Some(tombstone.start);
    }
    Ok((parsed.header, parsed.entries, parsed.tombstones))
}

/// Cuts a torn last line off at `torn_at`, or ends an unterminated parseable one with a newline.
/// Returns whether it cut a line off.
fn repair_end(path: &Path, torn_at: Option<u64>, terminated: bool) -> Result<bool> {
    let mut cut = false;
    if let Some(offset) = torn_at {
        cut = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .and_then(|file| repair_torn(file, offset))
            .with_context(|| format!("repairing session file {}", path.display()))?;
    } else if !terminated {
        OpenOptions::new()
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(b"\n").and_then(|()| file.sync_data()))
            .with_context(|| format!("repairing session file {}", path.display()))?;
    }
    Ok(cut)
}

/// Repairs the line at `offset` of `file`, which was torn when the file was parsed. Its writer may
/// have finished or removed it since, so the line is read again: one that is still torn is cut off,
/// a whole one with no newline gets one, and one that ends in a newline, or is gone, is left alone.
/// Returns whether the line was cut off.
fn repair_torn(mut file: File, offset: u64) -> io::Result<bool> {
    let mut segment = Vec::new();
    BufReader::new(RangeReader::new(&file, offset, None)).read_until(b'\n', &mut segment)?;
    if segment.is_empty() || segment.ends_with(b"\n") {
        return Ok(false);
    }
    let keep = |_: SessionEntry, _: Option<Span>, _: &mut ModelPool| Some(());
    let torn = matches!(
        parse_segment(&segment, offset, 1, false, &keep, &mut ModelPool::new()),
        Some(LineParse::Torn { .. })
    );
    if torn {
        file.set_len(offset)?;
        file.sync_all()?;
    } else {
        file.write_all(b"\n")?;
        file.sync_data()?;
    }
    Ok(torn)
}

/// The slots of the entries after the line at `anchor`, reading the file from `anchor.offset` only,
/// with the same end repair as `load_file`. `None` when the file does not hold the entry `anchor_id`
/// as a whole line at `anchor` (rewritten, shrunk or misplaced), so the caller loads the whole file.
pub(super) fn load_tail(path: &Path, anchor: Span, anchor_id: &str) -> Result<Option<Vec<Slot>>> {
    // A missing or non-regular path is left to the full load, which reads or refuses it.
    if !fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    let mut buf = Vec::new();
    File::open(path)
        .and_then(|mut file| {
            file.seek(SeekFrom::Start(anchor.offset))?;
            file.read_to_end(&mut buf)
        })
        .with_context(|| format!("reading session file {}", path.display()))?;
    let len = anchor.len as usize;
    if buf.get(len) != Some(&b'\n') {
        return Ok(None);
    }
    let line = String::from_utf8_lossy(&buf[..len]);
    let anchored = parse_entry(line.trim_end_matches(['\n', '\r']));
    if !anchored.is_ok_and(|entry| entry.id() == anchor_id) {
        return Ok(None);
    }
    let mut slots = Vec::new();
    let mut torn_at = None;
    let lines = parse_body_lines(
        &buf[len + 1..],
        anchor.offset + anchor.len + 1,
        true,
        &slot_from_line,
    );
    for line in lines {
        match line {
            LineParse::Entry(slot) => slots.push(slot),
            LineParse::Torn {
                start,
                terminated: false,
                ..
            } => torn_at = Some(start),
            LineParse::Torn { .. } => {}
        }
    }
    repair_end(path, torn_at, buf.ends_with(b"\n"))?;
    Ok(Some(slots))
}
