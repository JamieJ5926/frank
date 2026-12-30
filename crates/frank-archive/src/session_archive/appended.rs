use super::tool_rows::{calls_by_id, tool_rows_answering};
use super::*;
use std::io::{Read, Seek};

/// Writes the rows of one entry that landed in `path` at `end_offset`, the byte just past its
/// line, and advances that file's checkpoint to `end_offset`, in one transaction: the same message
/// rows and checkpoint offset an incremental pass writes for the same entry, except that a lane
/// file is left not current (`PASS_PENDING_MTIME_MS`). `first_seq` is the
/// entry's index in the whole file, as its slot holds it. The checkpoint never moves backwards
/// and never past the file: a stale offset (the file was rewritten under this entry) or one past
/// its end writes nothing, and the pass re-derives it. The `archived_file` key is the lossy path
/// string, as every pass write uses, and the hashes are the ones `position_hashes` computes over
/// `end_offset`, so the checkpoint is one the pass reads past instead of from byte 0. A row whose
/// conversion needs an entry outside this one is left to the pass's full read, which re-derives
/// every row this write made: a user message whose pre-reply entry is not here, and, in a root
/// file only, a tool result whose call is not in the nearest preceding assistant reply of the
/// file (or an unparsable line lies between), because a root file's tool rows need the call's
/// command. That reply is found by reading back from this entry's line. A lane file has no tool
/// rows from the transcript, so its tool results are written here.
///
/// No `usage_events` row is written here: that table is copied from the metrics `call` rows the
/// `CallSink` already feeds, so a call's usage is counted once, from that copy. This writes the
/// searchable `session_messages` rows.
pub fn insert_appended_entry(
    conn: &Connection,
    path: &Path,
    end_offset: u64,
    first_seq: usize,
    roles: &[String],
    entry: &SessionEntry,
) -> anyhow::Result<()> {
    let meta = fs::metadata(path)?;
    let size = i64::try_from(meta.len())?;
    let end_offset = i64::try_from(end_offset)?;
    if end_offset > size || end_offset <= 0 {
        return Ok(());
    }
    let file = path.to_string_lossy().into_owned();
    // The checkpoint this entry would land past: a stale offset, other roles or an older revision
    // keep the write to the pass, whose full read re-derives the rows.
    let held: Option<(i64, i64, String)> = conn
        .prepare_cached(
            "SELECT parsed_bytes, role_revision, roles FROM archived_file WHERE path = ?1",
        )?
        .query_row(params![&file], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    if let Some((parsed, revision, kept)) = &held {
        if *parsed >= end_offset || *revision < ROLE_REVISION || kept != &roles_key(roles) {
            return Ok(());
        }
    }
    // A checkpoint already held must end where this entry's line begins: advancing past this
    // entry's end over bytes that hold a dropped entry would skip it for every later pass, so a
    // held offset that is not this line's start keeps the write to the pass.
    let (mut handle, _) = open_transcript(path)?;
    let start = match line_start(&mut handle, u64::try_from(end_offset)?)? {
        Some(start) => start,
        None => return Ok(()),
    };
    match &held {
        // A held checkpoint must end where this entry's line begins: advancing past this
        // entry's end over bytes that hold a dropped entry would skip it for every later pass.
        Some((parsed, _, _)) if i64::try_from(start)? == *parsed => {}
        // A creation whose entry is not the file's first line leaps over every line before it,
        // none of which this push wrote: leave the checkpoint to the pass's full read.
        None if first_seq == 0 => {}
        _ => return Ok(()),
    }
    // The line on disk must be this entry: a rewrite since it was queued (a replacement line
    // at the same end offset) keeps the write to the pass, whose full read re-derives the rows.
    // The entry's `id` is on its first line of the serialized entry, and ids are unique in a
    // file, so the on-disk line naming this entry's id is this entry's line.
    if !line_names_id(
        &mut handle,
        start,
        u64::try_from(end_offset)?,
        entry.id(),
    )? {
        return Ok(());
    }
    // No row is written for a headerless file (`session_header` is `None`): the pass counts it
    // in `headerless_file` instead, so nothing here marks it read.
    let Some(header) = session_header(path)? else {
        return Ok(());
    };
    let is_root = !header.is_lane();
    let all = [entry];
    if rows::leaves_batch(&all) {
        return Ok(());
    }
    // The reply whose call a root file's tool result answers.
    let reply = if is_root && answers_unseen_call(&all) {
        match answering_reply(&mut handle, start, entry)? {
            Some(reply) => Some(reply),
            None => return Ok(()),
        }
    } else {
        None
    };
    let lane = header.lane.as_deref();
    let seat = header
        .child_composition
        .as_ref()
        .and_then(|composition| composition.seat.as_deref());
    // The checkpoint the file holds, if any: a creation has none, and its entry is the file's first.
    let held_checkpoint = read_checkpoint(conn, &file)?;
    // The workspace a checkpoint already holds wins: the pass inherits it, so a creation must name
    // the one a pass alone would. A push knows no source root, so it finds the file's own.
    let workspace = match &held_checkpoint {
        Some(checkpoint) => checkpoint.workspace.clone(),
        None => workspace(&file_root(path)?, path),
    };
    let turn = held_checkpoint
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |checkpoint| checkpoint.turn.clone());
    let child = header.child_composition.is_some();
    let (found, carried) = rows::rows_after_turn(&header.id, &all, first_seq, child, &turn)?;
    let tools = if is_root {
        tool_rows_answering(&calls_by_id(reply.as_slice()), &all, first_seq)?
    } else {
        Vec::new()
    };
    let roles_now = roles_key(roles);
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let (head_hash, tail_hash) =
        position_hashes(&mut handle, u64::try_from(end_offset)?)?;
    let mut report = Report::default();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    reconcile_appended_owner(&tx, &file, lane, seat)?;
    insert_rows(
        &tx,
        &found,
        roles,
        &file,
        &workspace,
        FRANK_SOURCE,
        &mut report,
        lane,
        seat,
    )?;
    write_tool_rows(
        &tx,
        &file,
        &workspace,
        FRANK_SOURCE,
        None,
        None,
        &tools,
    )?;
    let name = match renamed(&[entry.clone()]) {
        Some(Some(name)) => name,
        Some(None) => stem_name(path),
        None => held_checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.name.clone())
            .unwrap_or_else(|| stem_name(path)),
    };
    let seq = match &held_checkpoint {
        Some(checkpoint) => checkpoint.seq + i64::try_from(all.len())?,
        None => i64::try_from(first_seq + all.len())?,
    };
    // A root checkpoint this push creates at the first entry has walked every entry's tool rows
    // (`write_tool_rows` above), so it is indexed: leaving 0 would make the pass re-read the whole
    // file in `backfill_root_tool_rows`. A creation past the first entry (an earlier push was
    // dropped, or the sink was installed late) keeps 0 for that backfill. An indexed file has just
    // had its owners reconciled.
    let tool_indexed = match conn
        .prepare_cached("SELECT tool_indexed FROM archived_file WHERE path = ?1")?
        .query_row(params![&file], |row| row.get::<_, i64>(0))
        .optional()?
    {
        _ if !is_root => OWNERS_RECONCILED,
        Some(1 | OWNERS_RECONCILED) => OWNERS_RECONCILED,
        None if first_seq == 0 => OWNERS_RECONCILED,
        _ => 0,
    };
    tx.prepare_cached(
        "INSERT INTO archived_file \
         (path, workspace, session_id, name, mtime_ms, size, seq, archived_at_ms, source, \
         parsed_bytes, head_hash, tail_hash, roles, role_revision, tool_indexed, lane, turn) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) \
         ON CONFLICT(path) DO UPDATE SET workspace = excluded.workspace, \
         session_id = excluded.session_id, name = excluded.name, mtime_ms = excluded.mtime_ms, \
         size = excluded.size, seq = excluded.seq, archived_at_ms = excluded.archived_at_ms, \
         source = excluded.source, parsed_bytes = excluded.parsed_bytes, \
         head_hash = excluded.head_hash, tail_hash = excluded.tail_hash, roles = excluded.roles, \
         role_revision = excluded.role_revision, tool_indexed = excluded.tool_indexed, lane = excluded.lane, \
         turn = excluded.turn",
    )?
    .execute(params![
        &file,
        &workspace,
        &header.id,
        &name,
        if gets_lane_row(&header, FRANK_SOURCE, Path::new("/"), path) {
            PASS_PENDING_MTIME_MS
        } else {
            modified_ms(&meta)
        },
        end_offset,
        seq,
        now_ms,
        FRANK_SOURCE,
        end_offset,
        head_hash,
        tail_hash,
        roles_now,
        ROLE_REVISION,
        tool_indexed,
        header.is_lane(),
        carried,
    ])?;
    tx.commit()?;
    Ok(())
}

/// The nearest assistant reply before the line starting at `result_start` in `handle`, when it
/// makes the call `result` answers. Reads back one line at a time, parsed as `appended_entries`
/// parses them. `None` when that reply does not make the call, a line before it does not parse, or
/// the file starts first.
fn answering_reply<R: Read + Seek>(
    handle: &mut R,
    result_start: u64,
    result: &SessionEntry,
) -> anyhow::Result<Option<SessionEntry>> {
    let mut end = result_start;
    let mut line = Vec::new();
    while let Some(start) = line_start(&mut *handle, end)? {
        handle.seek(SeekFrom::Start(start))?;
        line.clear();
        handle.by_ref().take(end - start).read_to_end(&mut line)?;
        let text = String::from_utf8_lossy(&line);
        let Some(entry) = parse_entry_line(text.trim_end_matches(['\n', '\r'])) else {
            return Ok(None);
        };
        if matches!(&entry, SessionEntry::Message(message) if matches!(message.message, Message::Assistant(_)))
        {
            return Ok((!answers_unseen_call(&[&entry, result])).then_some(entry));
        }
        end = start;
    }
    Ok(None)
}

/// Whether the line `handle[start..end_offset]` carries `id` as one of its `"id"` values: the queued
/// entry and the line on disk are the same entry only then. Ids are unique in a file, and the
/// first `"id"` on a line is the entry's own (nested message ids, when a line has any, follow it).
fn line_names_id<R: Read + Seek>(
    handle: &mut R,
    start: u64,
    end_offset: u64,
    id: &str,
) -> anyhow::Result<bool> {
    handle.seek(SeekFrom::Start(start))?;
    let mut rest = handle.by_ref().take(end_offset - start);
    let mut needle = Vec::with_capacity(id.len() + 6);
    needle.extend_from_slice(b"\"id\":\"");
    needle.extend_from_slice(id.as_bytes());
    needle.extend_from_slice(b"\"");
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0_u8; 8192];
    loop {
        let read = rest.read(&mut buf)?;
        if read == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..read]);
        if tail.windows(needle.len()).any(|window| window == needle.as_slice()) {
            return Ok(true);
        }
        let keep = needle.len().saturating_sub(1);
        if tail.len() > keep {
            let drop = tail.len() - keep;
            tail.drain(..drop);
        }
    }
    Ok(false)
}

/// The offset where the entry whose line ends at `end_offset` starts: the byte just past the
/// newline before it. `None` when the byte at `end_offset - 1` is not a newline, so no line ends
/// there. Scans back from `end_offset` one chunk at a time, as `checkpoint_position` does.
fn line_start<R: Read + Seek>(handle: &mut R, end_offset: u64) -> anyhow::Result<Option<u64>> {
    if end_offset == 0 {
        return Ok(None);
    }
    handle.seek(SeekFrom::Start(end_offset - 1))?;
    let mut last = [0_u8; 1];
    handle.read_exact(&mut last)?;
    if last[0] != b'\n' {
        return Ok(None);
    }
    const CHUNK: usize = 64 * 1024;
    let mut end = end_offset - 1;
    let mut chunk = vec![0u8; CHUNK];
    while end > 0 {
        let start = end.saturating_sub(CHUNK as u64);
        let len = usize::try_from(end - start)?;
        handle.seek(SeekFrom::Start(start))?;
        handle.read_exact(&mut chunk[..len])?;
        if let Some(at) = chunk[..len].iter().rposition(|byte| *byte == b'\n') {
            return Ok(Some(start + at as u64 + 1));
        }
        end = start;
    }
    Ok(Some(0))
}

