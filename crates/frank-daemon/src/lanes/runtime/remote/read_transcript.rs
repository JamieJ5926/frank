use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::str::Utf8Error;

/// The whole lines of a session file from byte `after` on, with that offset. No `after`, or one past
/// the file's end (the file was replaced), reads the whole file from 0. A last line with no line break
/// yet is the writer's unfinished line: it is left out and the next read takes it. Only the bytes
/// from `after` on are read, so a poll of a long session reads what the lane added.
pub(super) fn read_transcript(
    path: &Path,
    after: Option<u64>,
) -> Result<(u64, Vec<String>), String> {
    let read_error = |error: std::io::Error| format!("read {}: {error}", path.display());
    let resolved = frank_session::session::store_caps::resolve_transcript(path)
        .unwrap_or_else(|| path.to_path_buf());
    // A swept transcript is `.jsonl.zst`: its offsets count plain-text bytes, so decode it first.
    if resolved.extension().is_some_and(|ext| ext == "zst") {
        let mut bytes = frank_session::session::store_caps::read_transcript(&resolved)
            .map_err(|error| format!("read {}: {error}", resolved.display()))?;
        let len = bytes.len() as u64;
        let at = after.filter(|after| *after <= len).unwrap_or(0);
        if at > 0 {
            bytes.drain(..at as usize);
        }
        let whole = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        bytes.truncate(whole);
        let text = String::from_utf8(bytes)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        return Ok((at, text.split_terminator('\n').map(str::to_owned).collect()));
    }
    let mut file = std::fs::File::open(&resolved).map_err(read_error)?;
    let len = file.metadata().map_err(read_error)?.len();
    let at = after.filter(|after| *after <= len).unwrap_or(0);
    if at > 0 {
        file.seek(SeekFrom::Start(at)).map_err(read_error)?;
    }
    // One line at a time: the suffix is never held whole beside the lines it becomes.
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut consumed = 0usize;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(read_error)? == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            break;
        }
        let text =
            std::str::from_utf8(&line).map_err(|error| utf8_error(path, consumed, &error))?;
        lines.push(text[..text.len() - 1].to_owned());
        consumed += line.len();
    }
    Ok((at, lines))
}

/// The same text `String::from_utf8` gives for the whole suffix, with the index counted from its start.
fn utf8_error(path: &Path, consumed: usize, error: &Utf8Error) -> String {
    let index = consumed + error.valid_up_to();
    match error.error_len() {
        Some(len) => format!(
            "read {}: invalid utf-8 sequence of {len} bytes from index {index}",
            path.display()
        ),
        None => format!(
            "read {}: incomplete utf-8 byte sequence from index {index}",
            path.display()
        ),
    }
}
