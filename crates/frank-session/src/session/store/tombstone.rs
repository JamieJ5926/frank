/// One line the store skipped when it read a session file: its 1-based line number, its size in
/// bytes with the newline, and why it was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    pub line: usize,
    pub bytes: u64,
    pub reason: String,
    /// Byte offset of the line in the file that was read.
    pub start: u64,
    /// The original line, newline included, when it was a complete line that did not decode.
    /// Absent for a torn tail, which the load cuts and must not write back.
    pub raw: Option<String>,
    /// Whether the line may be, or hold, a rewind record (`rewind::may_hold_rewind`).
    pub may_rewind: bool,
    /// Whether the load took the line out of the file, as it does a torn tail.
    pub cut: bool,
}
