use super::*;

/// What a session hands each entry whose line has landed in its plain file: the file's path, the
/// byte just past that entry's line, the entry's index in the file, and the entry. The runtime
/// installs the one that writes the archive row as the entry lands, so the periodic archive pass
/// only backfills what this missed; a session never knows where it goes. A kind that makes no
/// searchable row is still handed over: the checkpoint past it is what lets the pass skip the
/// bytes. The index travels with the entry because the archive row's seq is it.
pub type EntrySink =
    std::sync::Arc<dyn Fn(&Path, u64, usize, &SessionEntry) -> anyhow::Result<()> + Send + Sync>;

/// Where an entry's line starts in the session file, how long it is without its newline, and the
/// digits of the `seq` it ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) offset: u64,
    pub(super) len: u64,
    /// The digits of the line's trailing `,"seq":<digits>`, 0 when it has none. See `seq_digits`.
    pub(super) seq_digits: u8,
}

pub(super) fn span_of(offset: u64, line: &str) -> Span {
    // Every line `json_entry_line` returns ends in its newline, which the span leaves out.
    let text = &line[..line.len() - 1];
    Span { offset, len: text.len() as u64, seq_digits: seq_digits(text) }
}

/// The digits of the `,"seq":<digits>` a stored entry line ends with, before its final `}`, or 0
/// when `text` has no such tail. `text` is the line without its newline. `json_entry_line` writes
/// `seq` last, so only a line it wrote has one.
pub(super) fn seq_digits(text: &str) -> u8 {
    let Some(object) = text.strip_suffix('}') else {
        return 0;
    };
    let digits = object.trim_end_matches(|c: char| c.is_ascii_digit());
    let count = object.len() - digits.len();
    if count == 0 || !digits.ends_with(",\"seq\":") {
        return 0;
    }
    // More digits than a `u8` holds leave the line to the whole-body measure.
    u8::try_from(count).unwrap_or(0)
}

/// The byte just past a settled entry's line: its span plus the newline `len` excludes.
fn span_end(span: Span) -> u64 {
    span.offset.saturating_add(span.len).saturating_add(1)
}


impl SessionManager {
/// Installs the sink every entry that lands in this session's plain file is handed to as it
/// lands. Entries already settled into the file before the install are not handed over: the
/// archive pass reads them.
pub fn set_entry_sink(&mut self, sink: EntrySink) {
    if self.entry_sink.is_none() {
        self.last_hooked_end = self
            .slots
            .iter()
            .filter_map(|slot| slot.span)
            .map(|span| span_end(span))
            .max()
            .unwrap_or(0);
    }
    self.entry_sink = Some(sink);
}
/// Re-anchors the fired-for offset after a rewrite (failed appends taken back) moved every settled
/// span: the old offset names bytes already fired for at different ends, so a replacement entry
/// landed at an old end offset would be skipped. Past the surviving settled spans, the next
/// settled entry fires as new.
pub(super) fn reanchor_after_rewrite(&mut self) {
    self.last_hooked_end = self
        .slots
        .iter()
        .filter_map(|slot| slot.span)
        .map(span_end)
        .max()
        .unwrap_or(0);
}
/// Hands the entry sink every entry settled into the plain file past the last offset it was
/// fired for, in slot order, once each. A whole-file first write settles every buffered entry
/// at once, so firing only the pushed entry would hand none of the earlier ones over, and
/// advancing the sink's offset past them would lose them until the archive pass. The counter
/// advances past every entry attempted, failed ones included: the sink's own checkpoint is
/// the correctness record, and the pass backfills what a failed hand-over missed. A sink error
/// is a warning only, never an append failure.
pub(super) fn fire_entry_sink(&mut self) {
    let Some(sink) = self.entry_sink.clone() else {
        return;
    };
    let Some(path) = self.file.as_deref().map(plain_path) else {
        return;
    };
    for (end, index, entry) in self.collect_sink_entries() {
        if let Err(error) = sink(&path, end, index, &entry) {
            eprintln!("frank: warning: could not archive session entry: {error:#}");
        }
    }
}
/// Queues the entries settled since the last hand-over for the sink, to run on the transcript
/// writer thread right after the write already queued there: the sink is handed only entries
/// whose line has landed, and a first write's file does not exist until it runs. A whole-file
/// write that failed is tracked by the writer, which skips its sink with a warning.
pub(super) fn queue_entry_sink(&mut self) {
    let Some(sink) = self.entry_sink.clone() else {
        return;
    };
    let Some(path) = self.file.as_deref().map(plain_path) else {
        return;
    };
    let entries = self.collect_sink_entries();
    if entries.is_empty() {
        return;
    }
    if let Err(error) = TranscriptWriter::global().enqueue(WriterCmd::FireSink { sink, path, entries }) {
        eprintln!("frank: warning: could not queue the archive sink: {error:#}");
    }
}
/// Advances past each settled entry past the last hooked offset and reads its body, without
/// calling the sink.
fn collect_sink_entries(&mut self) -> Vec<(u64, usize, SessionEntry)> {
    let mut file = None;
    // Spans are settled in slot order and never move back, so the slots past the hooked offset
    // come after the last slot that ends at or before it. Searching from the back keeps an append
    // from re-checking every historical span; with no such slot, the call starts at slot zero.
    let start = self.slots.iter().rposition(|slot| {
        slot.span.is_some_and(|span| span_end(span) <= self.last_hooked_end)
    }).map_or(0, |index| index + 1);
    let mut entries = Vec::new();
    for index in start..self.slots.len() {
        let Some(span) = self.slots[index].span else {
            continue;
        };
        let end = span_end(span);
        if end <= self.last_hooked_end {
            continue;
        }
        self.last_hooked_end = end;
        match self.body_with(index, &mut file) {
            Ok(entry) => entries.push((end, index, entry.into_owned())),
            Err(error) => {
                eprintln!("frank: warning: could not read session entry for the archive sink: {error:#}");
            }
        }
    }
    entries
}
}
