//! Whether an offset of a reply sits inside quoted text: a fenced code block, an inline code span
//! or a double-quoted string. A rule fires on what the reply claims, never on what it quotes.

/// The quote state of one streaming reply, kept between deltas so earlier lines are read once. Only
/// a fenced block carries across lines, so the state is the fence open at each line start.
#[derive(Default)]
pub(super) struct Quotes {
    /// The bytes of complete lines read.
    read: usize,
    /// Each line start where the open fence changes, with the fence open from there: its delimiter
    /// byte and the length of its opening run.
    fences: Vec<(usize, Option<(u8, usize)>)>,
}

impl Quotes {
    /// Whether byte `offset` of `text` sits inside a fenced code block, an inline code span or a
    /// double-quoted string: a rule fires on what the reply claims, never on what it quotes.
    ///
    /// Every call for one value takes the same reply, grown only at its end. A span with no closing
    /// delimiter yet counts as inside, because the reminder is decided while the reply is still
    /// streaming: a span can open in one delta and close in a later one. A fenced block runs from an
    /// opening fence line to a closing one; an inline span runs from a backtick run to the next run of
    /// exactly that length on the same line; a double-quoted string runs from one `"` to the next on
    /// its own line, so an odd `"` quotes the rest of that line. A fence line counts at any indent
    /// depth, so every block the chat paints as code is skipped.
    pub(super) fn is_quoted(&mut self, text: &str, offset: usize) -> bool {
        self.read_lines(text);
        let end = offset.min(text.len());
        let start = if end >= self.read {
            self.read
        } else {
            text[..end].rfind('\n').map_or(0, |found| found + 1)
        };
        let changes = self.fences.partition_point(|&(from, _)| from <= start);
        // A line inside a fence is code, the closing run and the spaces after it included.
        if changes
            .checked_sub(1)
            .is_some_and(|last| self.fences[last].1.is_some())
        {
            return true;
        }
        let line_end = text[start..]
            .find('\n')
            .map_or(text.len(), |found| start + found);
        let line = &text[start..line_end];
        if opening_fence(line).is_some() {
            return true;
        }
        let bytes = line.as_bytes();
        // An inline code span and a double-quoted string do not cross a line, as the chat renders
        // them: a stray backtick quotes the rest of its own line and no later prose.
        let mut ticks: Option<usize> = None;
        let mut quotes = 0usize;
        let mut at = 0usize;
        let upto = end - start;
        while at < upto {
            if let Some(want) = ticks {
                let Some((found, width)) = backtick_run(bytes, at) else {
                    break;
                };
                if width == want {
                    if found + width > upto {
                        return true;
                    }
                    ticks = None;
                }
                at = found + width;
                continue;
            }
            match bytes[at] {
                b'"' => {
                    quotes += 1;
                    at += 1;
                }
                b'`' => {
                    let width = bytes[at..].iter().take_while(|byte| **byte == b'`').count();
                    ticks = Some(width);
                    at += width;
                }
                _ => at += 1,
            }
        }
        ticks.is_some() || quotes % 2 == 1
    }

    /// Takes in the lines completed since the last call.
    fn read_lines(&mut self, text: &str) {
        let mut fence = self.fences.last().and_then(|&(_, fence)| fence);
        while let Some(found) = text[self.read..].find('\n') {
            let line = &text[self.read..self.read + found];
            let after = match fence {
                Some((byte, len)) => (!closes_fence(line, byte, len)).then_some((byte, len)),
                None => opening_fence(line),
            };
            self.read += found + 1;
            if after != fence {
                fence = after;
                self.fences.push((self.read, fence));
            }
        }
    }
}

/// The fence a line opens: its delimiter byte and run length, when its first non-space byte starts
/// three or more backticks or tildes. A backtick fence whose info string holds a backtick is inline
/// code, not an opener, and must not swallow the rest of the reply.
fn opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches(' ');
    let byte = *trimmed.as_bytes().first()?;
    if byte != b'`' && byte != b'~' {
        return None;
    }
    let run = trimmed.bytes().take_while(|found| *found == byte).count();
    if run < 3 || (byte == b'`' && trimmed[run..].contains('`')) {
        return None;
    }
    Some((byte, run))
}

/// Whether a line closes the open fence: a run of the opening byte at least as long, and nothing but
/// spaces after it. A fenced line carrying an info string never closes.
fn closes_fence(line: &str, byte: u8, len: usize) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let run = trimmed.bytes().take_while(|found| *found == byte).count();
    run >= len && trimmed[run..].trim().is_empty()
}

/// The first backtick run at or after `at`: its byte index and length.
fn backtick_run(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let found = at + bytes[at..].iter().position(|byte| *byte == b'`')?;
    let width = bytes[found..]
        .iter()
        .take_while(|byte| **byte == b'`')
        .count();
    Some((found, width))
}
