//! The part of `read` that runs on a blocking thread: the refusal and the open it guards.
//!
//! Source: crates/frank-tools/src/read.rs (`ReadTool::admit`, `ReadTool::stream_window`).

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use frank_machine::host::local_read::{read_local, read_window_local, stat_local};
use frank_machine::host::{LineWindow, LineWindowSpec, truncate_visible};
use frank_tool_api::api::ReadScope;

use crate::env::Refuser;

/// What admits a file the read opens, owned so a blocking thread can hold it.
pub(super) struct Gate {
    pub(super) index: Option<Refuser>,
    pub(super) scope: Arc<ReadScope>,
    pub(super) cwd: PathBuf,
}

impl Gate {
    /// The session index is refused, then the read scope. Every path a format reader opens goes
    /// through here, so the refusal checks the path the open uses.
    pub(super) fn admit(&self, path: &Path) -> Result<()> {
        crate::env::refuse(self.index.as_ref(), path)?;
        self.scope.admit(path, &self.cwd)
    }
}

/// What a plain read of a local file got.
pub(super) enum Loaded {
    Window(LineWindow),
    Bytes(Vec<u8>),
}

/// The window of a file over `stream`'s byte limit, else the whole file. `stream` is `None` when
/// a selector or `summary` needs the whole text.
pub(super) fn load(path: &Path, stream: Option<(LineWindowSpec, usize)>) -> Result<Loaded> {
    if let Some((spec, max_bytes)) = stream
        && let Some(stat) = stat_local(path)?
        && usize::try_from(stat.len).unwrap_or(usize::MAX) > max_bytes
        && let Some(window) = text_window(read_window_local(path, spec))
    {
        return Ok(Loaded::Window(window));
    }
    Ok(Loaded::Bytes(read_local(path)?))
}

/// A recognized playbook: rendered through the block renderer. Over `max_bytes` with a window
/// spec, the file streams line by line and only the rendered window is kept, so memory stays
/// bounded; otherwise the whole rendered file is returned.
pub(super) fn load_playbook(
    path: &Path,
    stream: Option<(LineWindowSpec, usize)>,
    flags: &[(&str, bool)],
) -> Result<Loaded> {
    if let Some((spec, max_bytes)) = stream
        && let Some(stat) = stat_local(path)?
        && usize::try_from(stat.len).unwrap_or(usize::MAX) > max_bytes
    {
        let file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut reader = BufReader::new(file);
        let mut renderer = frank_fmt::text::BlockRenderer::new(flags);
        let mut window = RenderedWindow::new(spec);
        let mut buf = Vec::new();
        let mut saw_kept = false;
        let mut ended_with_newline = false;
        loop {
            buf.clear();
            let read = reader
                .read_until(b'\n', &mut buf)
                .with_context(|| format!("cannot read {}", path.display()))?;
            if read == 0 {
                break;
            }
            let line = std::str::from_utf8(&buf)
                .map_err(|_| anyhow!("{} is not valid UTF-8 text", path.display()))?;
            if renderer.keep(line) {
                window.feed(line);
                saw_kept = true;
                ended_with_newline = line.ends_with('\n');
            }
        }
        // A trailing newline leaves an empty line after it, as `split('\n')` counts it (and as
        // an empty rendered text counts one empty line).
        if !saw_kept || ended_with_newline {
            window.end_line("");
        }
        return Ok(Loaded::Window(window.finish()));
    }
    let bytes = read_local(path)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("{} is not valid UTF-8 text", path.display()))?;
    Ok(Loaded::Bytes(
        frank_fmt::text::render_blocks(text, flags).into_bytes(),
    ))
}

/// `LineWindow` of an already-rendered stream, applying `LineWindowBuilder`'s window and byte
/// budget rules without holding the rendered text whole. `window_of` and `LineWindowBuilder`
/// are private to `frank_machine::host`, so the public `LineWindow` fields are filled directly.
struct RenderedWindow {
    spec: LineWindowSpec,
    head: Vec<u8>,
    total_bytes: usize,
    line: usize,
    lines: Vec<String>,
    kept_bytes: usize,
    first_line_len: usize,
    overflow_at: Option<usize>,
}

impl RenderedWindow {
    fn new(spec: LineWindowSpec) -> Self {
        Self {
            spec,
            head: Vec::new(),
            total_bytes: 0,
            line: 0,
            lines: Vec::new(),
            kept_bytes: 0,
            first_line_len: 0,
            overflow_at: None,
        }
    }

    /// Feeds one kept rendered line, with its trailing `\n` when it has one.
    fn feed(&mut self, rendered: &str) {
        const HEAD_BYTES: usize = 64;
        let room = HEAD_BYTES - self.head.len();
        self.head
            .extend_from_slice(&rendered.as_bytes()[..room.min(rendered.len())]);
        self.total_bytes += rendered.len();
        let text = rendered.strip_suffix('\n').unwrap_or(rendered);
        self.end_line(text);
    }

    fn end_line(&mut self, text: &str) {
        if self.line == self.spec.skip {
            self.first_line_len = text.len();
        }
        let in_window = self.line >= self.spec.skip
            && self.line - self.spec.skip < self.spec.keep
            && self.overflow_at.is_none_or(|at| self.line <= at + 1);
        if in_window {
            // Like `LineWindowBuilder`, keep at most `max_bytes + 4` bytes of the line before
            // cutting visible width, so a cut multi-byte character still overflows max_bytes.
            let mut end = self.spec.max_bytes.saturating_add(4).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let cut = &text[..end];
            let shown = if self.spec.max_width == 0 {
                Cow::Borrowed(cut)
            } else {
                truncate_visible(cut, self.spec.max_width)
            };
            let size = usize::from(!self.lines.is_empty()) + shown.len();
            if self.kept_bytes + size > self.spec.max_bytes {
                self.overflow_at.get_or_insert(self.line);
            } else {
                self.kept_bytes += size;
            }
            self.lines.push(shown.into_owned());
        }
        self.line += 1;
    }

    fn finish(self) -> LineWindow {
        LineWindow {
            head: self.head,
            lines: self.lines,
            first_line_len: self.first_line_len,
            total_lines: self.line,
            total_bytes: self.total_bytes,
        }
    }
}

/// The window, unless it cannot be read as UTF-8 text or the file is an image: the whole-file
/// read answers those and reports any real error.
pub(super) fn text_window(read: Result<LineWindow>) -> Option<LineWindow> {
    read.ok()
        .filter(|window| ::image::guess_format(&window.head).is_err())
}
