//! LF-only JSONL framing for the stdio RPC mode and the daemon wire. A record ends at `\n`
//! and nothing else: U+2028 and U+2029 inside a payload do not split it, which is why this
//! does not use Node-style readline.
//!
//! Source: pi `packages/coding-agent/src/modes/rpc/jsonl.ts@746d995`.

use serde::Serialize;
use std::io::{self, BufRead, Write};

/// Reads records from a buffered reader, one per `next_line` call. A record may hold at most
/// `max_record_bytes`, terminator included, so one unterminated line cannot grow the buffer without end.
pub struct JsonlLines<R> {
    reader: R,
    max_record_bytes: usize,
    /// The settings key the cap came from, named in the error a record over the cap returns.
    key: &'static str,
}

impl<R: BufRead> JsonlLines<R> {
    pub fn new(reader: R, max_record_bytes: usize, key: &'static str) -> Self {
        Self {
            reader,
            max_record_bytes,
            key,
        }
    }

    /// The next record without its terminator, decoded as lossy UTF-8, or `None` at end of input.
    pub fn next_line(&mut self) -> io::Result<Option<String>> {
        Ok(self
            .next_bytes()?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// The bytes of the next record without its terminator, or `None` at end of input. A `\r`
    /// directly before the `\n` is removed too. A final record with no terminator is returned as is.
    /// A caller that must refuse non-UTF-8 decodes these bytes itself.
    pub fn next_bytes(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        loop {
            let (used, done) = match self.reader.fill_buf() {
                Ok([]) => break,
                Ok(available) => {
                    let (used, done) = match available.iter().position(|&byte| byte == b'\n') {
                        Some(at) => (at + 1, true),
                        None => (available.len(), false),
                    };
                    if buf.len() + used > self.max_record_bytes {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "record exceeds {} ({} bytes)",
                                self.key, self.max_record_bytes
                            ),
                        ));
                    }
                    buf.extend_from_slice(&available[..used]);
                    (used, done)
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            self.reader.consume(used);
            if done {
                break;
            }
        }
        if buf.is_empty() {
            return Ok(None);
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(Some(buf))
    }
}

/// The JSON text of `value` followed by `\n`.
pub fn to_line<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Writes one record and flushes, so a reader on the other end never waits on a buffer.
pub fn write_record<W: Write, T: Serialize + ?Sized>(writer: &mut W, value: &T) -> io::Result<()> {
    let line = to_line(value).map_err(io::Error::other)?;
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

