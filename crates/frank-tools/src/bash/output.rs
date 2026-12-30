//! What a command printed, kept as the model reads it: the tail inside the tool limits, the
//! spill file that holds the whole run, and the head kept beside the tail.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio::time::Sleep;

use super::minify::minimize;
use crate::jobs::queue_unlink;
use frank_fmt::format::OMISSION_MARKER;
use frank_fmt::truncate::{ToolLimits, TruncatedBy, format_size, truncate_tail, truncate_tail_to};
use frank_machine::host::bash_config::BashConfig;
use frank_tool_api::spill::{SpillConfig, SpillFiles};

/// Completes when `timer` fires. With no timer it never completes, so its select branch stays idle.
pub(crate) async fn until(timer: &mut Option<Pin<Box<Sleep>>>) {
    match timer {
        Some(timer) => timer.await,
        None => std::future::pending().await,
    }
}

/// What a finished command printed, after the tool limits.
pub(crate) struct Output {
    /// The start of an output whose middle was elided, joined to `text` by an omission marker.
    /// Empty when nothing was elided.
    pub(super) head: String,
    /// Lines in `head`.
    head_lines: usize,
    /// Bytes the middle of an over-limit output lost.
    elided_bytes: usize,
    /// A line was cut to `bash.outputMaxColumns`, so the notice says the lines are shortened.
    columns_cut: bool,
    /// The tail that survives the limits.
    pub(super) text: String,
    pub(super) truncated: bool,
    truncated_by: Option<TruncatedBy>,
    total_lines: usize,
    minified: bool,
    /// The tail was cut from its front, so the minimised text may start mid-line.
    pub(super) trimmed: bool,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
    last_line_bytes: usize,
    pub(super) full_output_handle: Option<String>,
    /// The spill file the full output went to, so a reply no call takes can remove it.
    full_output_path: Option<PathBuf>,
    /// The spill file does not hold the whole output: its middle was elided, or a pty capture
    /// ended early before the file was written.
    pub(super) partial: bool,
}

impl Output {
    /// Removes the spill file of an output no reply takes. A file that cannot be removed is left for
    /// the spill sweep.
    pub(crate) fn remove_spill(&self) {
        if let Some(path) = &self.full_output_path {
            queue_unlink(path.clone());
        }
    }

    /// The line that says what was cut and where the full output is, or nothing if nothing was cut.
    pub(super) fn notice(&self, max_bytes: usize) -> Option<String> {
        let label = if self.partial {
            "Partial output"
        } else {
            "Full output"
        };
        let columns = if self.columns_cut {
            ", long lines cut"
        } else {
            ""
        };
        if !self.truncated {
            // The minimised text fits, but the output was longer than the retained window.
            let minimised = self.minified && self.trimmed;
            if !minimised && !self.columns_cut {
                return None;
            }
            let handle = self.full_output_handle.as_deref()?;
            let url = frank_tool_api::spill::artifact_url(handle);
            return Some(if minimised {
                format!(
                    "\n\n[Minimised from the {} lines the command printed{columns}. {label}: {url}]",
                    self.total_lines,
                )
            } else {
                format!("\n\n[Long lines cut to bash.outputMaxColumns. {label}: {url}]")
            });
        }
        let handle = self.full_output_handle.as_deref()?;
        if !self.head.is_empty() {
            return Some(format!(
                "\n\n[Showing first {} and last {} of {} lines ({} omitted). {label}: {}]",
                self.head_lines,
                self.output_lines,
                self.total_lines,
                format_size(self.elided_bytes),
                frank_tool_api::spill::artifact_url(handle),
            ));
        }
        let end = self.total_lines;
        let start = (end + 1).saturating_sub(self.output_lines);
        let cut = if self.last_line_partial {
            " (final line cut)"
        } else {
            ""
        };
        Some(if self.minified {
            format!(
                "\n\n[Minimised: showing the last {} of the {end} lines the command printed{cut}{columns}. {label}: {}]",
                self.output_lines,
                frank_tool_api::spill::artifact_url(handle),
            )
        } else if self.last_line_partial {
            format!(
                "\n\n[Showing last {} of line {end} (line is {}){columns}. {label}: {}]",
                format_size(self.output_bytes),
                format_size(self.last_line_bytes),
                frank_tool_api::spill::artifact_url(handle),
            )
        } else if matches!(self.truncated_by, Some(TruncatedBy::Lines)) {
            format!(
                "\n\n[Showing lines {start}-{end} of {end}{columns}. {label}: {}]",
                frank_tool_api::spill::artifact_url(handle),
            )
        } else {
            format!(
                "\n\n[Showing lines {start}-{end} of {end} ({} limit{columns}). {label}: {}]",
                format_size(max_bytes),
                frank_tool_api::spill::artifact_url(handle),
            )
        })
    }
}

/// The bytes of U+FFFD, which an invalid UTF-8 sequence decodes to.
const REPLACEMENT_BYTES: usize = '\u{FFFD}'.len_utf8();

/// Collects a command's output as it arrives. It keeps a tail for the model, and once output
/// passes a limit it spills everything to a file.
pub(crate) struct OutputBuffer {
    limits: ToolLimits,
    config: BashConfig,
    /// The spill files this buffer writes, named and swept by `spill.rs`.
    spill_files: SpillFiles,
    /// The newest bytes: all of them until a spill, then the last `tail_retention_multiplier`
    /// times `max_bytes`.
    tail: Vec<u8>,
    /// The first `resultHeadBytes` of the output, kept from the start so an elided result can show
    /// what the command printed first, as the reference harness's output sink keeps `headBytes`.
    head: Vec<u8>,
    /// Raw bytes read, as pi's `totalRawBytes`.
    total_bytes: usize,
    /// Bytes after UTF-8 decoding, as pi's `totalDecodedBytes`: an invalid byte counts as the
    /// 3-byte replacement character.
    decoded_bytes: usize,
    /// An incomplete UTF-8 sequence at the end of the last read, which the next read finishes.
    pending: Vec<u8>,
    newlines: usize,
    /// Decoded bytes since the last newline, as pi's `currentLineBytes`.
    line_bytes: usize,
    spill: Option<Spill>,
    /// Set once `trim_tail` has dropped bytes, so the tail may start in the middle of a line.
    trimmed: bool,
}

/// The spill file for one command. Its head is written as output arrives. Past the head, only the
/// newest `streamTailBytes` stay in memory until the command ends, so the file never holds more
/// than the head and that tail.
struct Spill {
    handle: String,
    path: PathBuf,
    file: tokio::fs::File,
    head_written: usize,
    tail: VecDeque<u8>,
    omitted: bool,
}

impl Spill {
    async fn write(&mut self, bytes: &[u8], config: &BashConfig) -> Result<()> {
        let head_room = config.stream_head_bytes - self.head_written;
        let (head, rest) = bytes.split_at(head_room.min(bytes.len()));
        self.file.write_all(head).await?;
        self.head_written += head.len();
        self.tail.extend(rest);
        if self.tail.len() > config.stream_tail_bytes {
            let dropped = self.tail.len() - config.stream_tail_bytes;
            self.tail.drain(..dropped);
            self.omitted = true;
        }
        Ok(())
    }

    /// Writes the kept tail. If the middle was dropped, or the tail would take the file past
    /// `spillMaxBytes`, the marker says so and the newest bytes that still fit are kept.
    /// Returns whether the middle was elided.
    async fn finish(&mut self, config: &BashConfig) -> Result<bool> {
        let room = config.spill_max_bytes.saturating_sub(self.head_written);
        let elided = self.omitted || self.tail.len() > room;
        let room = if elided {
            self.file.write_all(OMISSION_MARKER.as_bytes()).await?;
            room.saturating_sub(OMISSION_MARKER.len())
        } else {
            room
        };
        let len = self.tail.len();
        let kept = room.min(len);
        self.file
            .write_all(&self.tail.make_contiguous()[len - kept..])
            .await?;
        self.file.flush().await?;
        Ok(elided)
    }
}

impl OutputBuffer {
    pub(crate) fn new(limits: ToolLimits, config: BashConfig, scratch_dir: PathBuf) -> Self {
        let spill_files = SpillFiles::new(&spill_config(&config), &scratch_dir);
        Self {
            limits,
            config,
            spill_files,
            tail: Vec::new(),
            head: Vec::new(),
            total_bytes: 0,
            decoded_bytes: 0,
            pending: Vec::new(),
            newlines: 0,
            line_bytes: 0,
            spill: None,
            trimmed: false,
        }
    }

    pub(crate) async fn append(&mut self, bytes: &[u8]) -> Result<()> {
        self.total_bytes += bytes.len();
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count();
        self.count_decoded(bytes);
        let head_room = self
            .config
            .result_head_bytes
            .saturating_sub(self.head.len());
        self.head
            .extend_from_slice(&bytes[..head_room.min(bytes.len())]);
        self.tail.extend_from_slice(bytes);
        if let Some(spill) = self.spill.as_mut() {
            spill.write(bytes, &self.config).await?;
        } else if self.over_limit() {
            self.start_spill().await?;
        }
        self.trim_tail();
        Ok(())
    }

    fn over_limit(&self) -> bool {
        self.total_bytes > self.limits.max_bytes
            || self.decoded_bytes > self.limits.max_bytes
            || self.total_lines() > self.limits.max_lines
    }

    /// Lines counted as pi does: completed lines, plus the open line when it has bytes.
    fn total_lines(&self) -> usize {
        self.newlines + usize::from(self.line_bytes > 0)
    }

    /// Counts `bytes` as pi's streaming decoder does: a valid character keeps its length, an
    /// invalid sequence becomes one replacement character, and an incomplete sequence at the end
    /// waits in `pending` for the next read (pi: core/tools/output-accumulator.ts:182-190).
    fn count_decoded(&mut self, bytes: &[u8]) {
        let input: Cow<[u8]> = if self.pending.is_empty() {
            Cow::Borrowed(bytes)
        } else {
            let mut joined = std::mem::take(&mut self.pending);
            joined.extend_from_slice(bytes);
            Cow::Owned(joined)
        };
        let mut rest: &[u8] = &input;
        loop {
            let error = match std::str::from_utf8(rest) {
                Ok(_) => {
                    self.count_valid(rest);
                    return;
                }
                Err(error) => error,
            };
            let valid = error.valid_up_to();
            self.count_valid(&rest[..valid]);
            match error.error_len() {
                Some(len) => {
                    self.count_replacement();
                    rest = &rest[valid + len..];
                }
                None => {
                    self.pending.extend_from_slice(&rest[valid..]);
                    return;
                }
            }
        }
    }

    /// Counts valid decoded bytes. The bytes after the last newline are the open line.
    fn count_valid(&mut self, bytes: &[u8]) {
        self.decoded_bytes += bytes.len();
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(last) => self.line_bytes = bytes.len() - last - 1,
            None => self.line_bytes += bytes.len(),
        }
    }

    /// Counts one replacement character, which is 3 bytes in both the output and the open line.
    fn count_replacement(&mut self) {
        self.decoded_bytes += REPLACEMENT_BYTES;
        self.line_bytes += REPLACEMENT_BYTES;
    }

    async fn start_spill(&mut self) -> Result<()> {
        let (handle, path, file) = self.spill_files.create()?;
        let spill = self.spill.insert(Spill {
            handle,
            path,
            file: tokio::fs::File::from_std(file),
            head_written: 0,
            tail: VecDeque::new(),
            omitted: false,
        });
        // Stored before the tail is written, so a failed write leaves the file to the buffer's drop.
        spill.write(&self.tail, &self.config).await?;
        Ok(())
    }

    fn trim_tail(&mut self) {
        let keep = self
            .limits
            .max_bytes
            .saturating_mul(self.config.tail_retention_multiplier);
        if self.tail.len() <= keep {
            return;
        }
        let mut cut = self.tail.len() - keep;
        // Start the kept tail on a UTF-8 character boundary.
        while cut < self.tail.len() && (self.tail[cut] & 0xC0) == 0x80 {
            cut += 1;
        }
        self.tail.drain(..cut);
        self.trimmed = true;
    }

    pub(crate) async fn finish(mut self) -> Result<Output> {
        if !self.pending.is_empty() {
            // The end of the output decodes an incomplete sequence as one replacement character.
            self.pending.clear();
            self.count_replacement();
        }
        if self.spill.is_none() && self.over_limit() {
            self.start_spill().await?;
        }
        let (text, columns_cut) = {
            let decoded = String::from_utf8_lossy(&self.tail);
            let text = if self.config.minify.enabled {
                // A tail cut from its front starts mid-line, so its first line is a fragment and
                // is dropped. A tail with no newline before its last one is one fragment, and it is kept.
                let all: &str = &decoded;
                let body = all.strip_suffix('\n').unwrap_or(all);
                let whole = match body.find('\n') {
                    Some(at) if self.trimmed => &all[at + 1..],
                    _ => all,
                };
                Cow::Owned(minimize(
                    whole,
                    self.config.minify.repeat_threshold,
                    self.trimmed,
                ))
            } else {
                decoded
            };
            cap_columns(&text, self.config.output_max_columns)
        };
        // Read before a cut line starts a spill of its own, which does not make the result
        // truncated. With no spill yet the tail still holds every byte.
        let over_limits = self.spill.is_some();
        if columns_cut && !over_limits {
            self.start_spill().await?;
        }
        let partial = match self.spill.as_mut() {
            Some(spill) => spill.finish(&self.config).await?,
            None => false,
        };
        let spill = self.spill.take();
        // The tool limits decide whether the result is cut. A cut result whose retained text no
        // longer fits the two windows then keeps both ends, `bash.resultHeadBytes` from the start
        // and `resultTailBytes` from the end, with the middle elided, as the reference harness's output sink does.
        // An output that fits, or one the line limit alone cut, keeps the whole text as the tail.
        let mut truncation = truncate_tail(&text, self.limits);
        let cut = truncation.truncated;
        let cut_by = truncation.truncated_by;
        if cut {
            truncation = truncate_tail_to(
                &text,
                self.limits.max_lines,
                self.config.result_tail_bytes.max(1),
            );
        }
        let window = self.config.result_head_bytes + self.config.result_tail_bytes;
        let total_lines = self.total_lines();
        // One line is split by characters, and pi's own notice for that case says more than a
        // first-and-last count of one line would, so the head window is for multi-line output.
        let head = (cut && total_lines > 1 && text.len() > window)
            .then(|| head_text(&self.head, self.config.output_max_columns));
        // Judged on the minimised text, which is what the model reads. The spill keeps the raw
        // output either way, so a collapsed output that fits is not offered a read.
        let truncated = if self.config.minify.enabled {
            cut
        } else {
            over_limits
        };
        let truncated_by = truncated.then(|| {
            cut_by.unwrap_or(if self.decoded_bytes > self.limits.max_bytes {
                TruncatedBy::Bytes
            } else {
                TruncatedBy::Lines
            })
        });
        let mut output = Output {
            head: String::new(),
            head_lines: 0,
            elided_bytes: 0,
            columns_cut,
            text: truncation.content,
            truncated,
            truncated_by,
            total_lines,
            minified: self.config.minify.enabled,
            trimmed: self.trimmed,
            output_lines: truncation.output_lines,
            output_bytes: truncation.output_bytes,
            last_line_partial: truncation.last_line_partial,
            last_line_bytes: self.line_bytes,
            full_output_path: spill.as_ref().map(|spill| spill.path.clone()),
            full_output_handle: spill.map(|spill| spill.handle),
            partial,
        };
        if let Some(head) = head {
            output.head_lines = head.lines().count();
            output.output_bytes = head.len() + output.text.len();
            output.elided_bytes = self.decoded_bytes.saturating_sub(output.output_bytes);
            output.head = head;
            output.last_line_partial = false;
        }
        Ok(output)
    }
}

/// Removes the spill file of a buffer that is dropped before `finish` hands the file to an
/// `Output`. A finished buffer has no spill left here, so the file its reply names survives.
impl Drop for OutputBuffer {
    fn drop(&mut self) {
        if let Some(spill) = &self.spill {
            queue_unlink(spill.path.clone());
        }
    }
}

/// The spill settings `SpillFiles` names and sizes its files with, read from the bash config.
fn spill_config(config: &BashConfig) -> SpillConfig {
    SpillConfig {
        spill_dir: config.spill_dir.clone(),
        spill_file_prefix: config.spill_file_prefix.clone(),
        spill_file_extension: config.spill_file_extension.clone(),
        spill_max_bytes: config.spill_max_bytes,
        spill_max_total_bytes: config.spill_max_total_bytes,
        spill_retain_secs: config.spill_retain_secs,
        spill_protect_secs: config.spill_protect_secs,
    }
}

/// The head window as text: the start of the output up to the last whole line in
/// `resultHeadBytes`, so a line never appears in both the head and the tail.
fn head_text(raw: &[u8], max_columns: usize) -> String {
    let text = String::from_utf8_lossy(raw);
    let whole = match text.rfind('\n') {
        Some(at) => &text[..=at],
        None => &*text,
    };
    cap_columns(whole, max_columns).0
}

/// Cuts every line in `text` to `max_bytes`, marking the cut with an ellipsis, and says whether any
/// line was cut. `0` keeps whole lines. One minified line cannot then fill the window, which is
/// The reference harness's `tools.outputMaxColumns`.
fn cap_columns(text: &str, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 {
        return (text.to_owned(), false);
    }
    let mut out = String::with_capacity(text.len());
    let mut cut_any = false;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if line.len() <= max_bytes {
            out.push_str(line);
            continue;
        }
        let mut cut = max_bytes;
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&line[..cut]);
        out.push('…');
        cut_any = true;
    }
    (out, cut_any)
}
