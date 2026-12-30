//! Where a tool's files and commands live: this machine, or a guest reached over ssh.
//!
//! One trait, [`ToolHost`], is the whole surface a tool uses to touch a filesystem or run a
//! command. [`LocalHost`] is the machine Frank runs on, and is what every tool did before this
//! seam existed. [`SshHost`] runs the same operations on a guest through the ssh transport
//! [`crate::host::remote`] already uses: `cat` reads, a temp-then-rename write, `ls` lists, a shell
//! test stats, and `spawn` runs a command under the same exit-marker protocol as a remote `bash`
//! call, so a dropped transport is never read as the command failing.
//!
//! A tool receives a [`HostBinding`]: the host and the working directory on that host. When
//! `tools.host` is `ssh:user@host`, the binding's directory is the guest directory, so a relative
//! path a model names resolves on the guest and an absolute one is taken as a guest path.
//!
//! Source: a donor's remote filesystem provider (one filesystem provider behind a remote transport,
//! with each failure mapped to the provider's own error) and the earlier Frank ssh transport
//! `crates/frank_iso/src/ssh.rs` at b134a9536 (the exit-marker protocol, reused from `host/remote.rs`).

pub mod bash_config;
pub mod local_read;
pub mod remote;
pub mod shell;

use std::borrow::Cow;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::{Chars, from_utf8};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_fs::durable_write::durable_write;
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group, new_session};
use frank_proc::shell_quote;
use frank_tool_trait::types::BoxFuture;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::Sender;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::host::bash_config::BashConfig;
use crate::host::remote::{RemoteConfig, RemoteSpec};
use frank_types::ToolName;

/// What a host reports about one path. `None` from [`ToolHost::stat`] is a path that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub kind: FileKind,
    /// Bytes of a regular file; `0` for anything else.
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// One entry of [`ToolHost::list_dir`], without `.` or `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: FileKind,
}

/// One command's whole output. A command runs to its end, or is killed by the tool's timeout or
/// cancellation and reports what it printed first.
pub struct HostOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stop: HostStop,
    /// The guest's stdin-EOF lease state, `armed` or `unarmed: <why>`. Only an ssh guest sets it.
    pub lease: Option<String>,
}

/// The guest exit status that means a `stat` probe found nothing. Any other status is a real
/// failure and carries the guest's own message.
const MISSING_STATUS: i32 = 44;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStop {
    None,
    Aborted,
    TimedOut,
    /// The deadline fell after the guest command had exited, so a background child only held the
    /// output pipes; the status is the command's own.
    CutAtDeadline,
}

/// One command call: what to run, where on the host, with what environment, and when to give up.
pub struct SpawnCall<'a> {
    pub command: &'a str,
    /// Directory on the host. A guest path for [`SshHost`].
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    /// Cancel, or reach `timeout`, and the command's process group is killed. Its output up to
    /// that point comes back in the [`HostOutput`].
    pub cancel: &'a CancellationToken,
    pub timeout: Option<f64>,
    /// Milliseconds a leftover child of the command gets after SIGTERM, from
    /// `bash.killGraceMs`.
    pub grace_ms: u64,
    /// When set, stdout and stderr go here in chunks as they arrive instead of into the
    /// [`HostOutput`]; the stderr `lease: ` line is taken out and returned as the lease.
    pub chunks: Option<Sender<Vec<u8>>>,
    /// Bytes per read from the command's pipes when `chunks` is set.
    pub chunk_bytes: usize,
    /// Stderr bytes kept on `HostOutput` for a failed ssh's error line. The full stream still
    /// goes to `chunks`. A remote bash call sets this from `bash.resultTailBytes`.
    pub excerpt_bytes: usize,
}

/// Bytes of a file's start a [`LineWindow`] keeps, for the image check. A magic number is far shorter.
const WINDOW_HEAD_BYTES: usize = 64;

/// Bytes per read from a local file while a window streams. The file is never held whole.
const WINDOW_CHUNK_BYTES: usize = 64 * 1024;

/// Which lines of a file a [`ToolHost::read_window`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineWindowSpec {
    /// Lines to skip from the top of the file.
    pub skip: usize,
    /// Most lines to keep after the skipped ones.
    pub keep: usize,
    /// Most bytes the kept lines take, `\n` separators included. The first line that does not fit
    /// is kept too, cut so it is longer than this, which tells the caller the window overflows.
    pub max_bytes: usize,
    /// Visible cells a line is cut to, as `read.maxLineWidth` cuts it. `0` keeps lines whole.
    pub max_width: usize,
}

/// The part of a file a windowed read prints. Each line is cut to `max_width` cells, and the
/// budget counts the cut lines, so the window matches what the whole file would print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineWindow {
    /// The first bytes of the file, up to [`WINDOW_HEAD_BYTES`].
    pub head: Vec<u8>,
    /// Lines `skip..skip + keep`, kept while they fit `max_bytes`.
    pub lines: Vec<String>,
    /// The true byte length of line `skip`, `0` when there is none.
    pub first_line_len: usize,
    /// The file's lines, counted as `split('\n')` counts them.
    pub total_lines: usize,
    pub total_bytes: usize,
}

/// The filesystem and command surface one tool reaches its work through.
pub trait ToolHost {
    /// `local`, or the guest's `user@host`, for the result's details and error text.
    fn describe(&self) -> String;

    /// The whole file. A missing or unreadable path is an error that names it.
    fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<u8>>>;

    /// The lines of a file that `spec` selects. A file that is not UTF-8 fails the read, wherever
    /// the bad bytes are. The default reads the whole file.
    fn read_window<'a>(
        &'a self,
        path: &'a Path,
        spec: LineWindowSpec,
    ) -> BoxFuture<'a, Result<LineWindow>> {
        Box::pin(async move {
            let bytes = self.read_file(path).await?;
            window_of(path, &bytes, spec)
        })
    }

    /// Replaces the file, creating its parent directories.
    fn write_file<'a>(&'a self, path: &'a Path, bytes: &'a [u8]) -> BoxFuture<'a, Result<()>>;

    /// The entries of a directory, without `.` or `..`.
    fn list_dir<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<DirEntry>>>;

    /// The path's kind and size, or `None` when it is not there.
    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<FileStat>>>;

    fn remove_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<()>>;

    /// Runs one command to its end and returns what it printed.
    fn spawn<'a>(&'a self, call: SpawnCall<'a>) -> BoxFuture<'a, Result<HostOutput>>;
}

/// A tool's host and the working directory on it. A relative path a tool resolves lands in
/// [`HostBinding::cwd`], which is the run's directory on a local host and the guest directory on
/// an ssh host.
#[derive(Clone)]
pub struct HostBinding {
    host: Rc<dyn ToolHost>,
    cwd: PathBuf,
    local: bool,
}

/// The path checks a local host applies before it touches a file: the sandbox's read and write
/// refusals. The sandbox implements it where it is wired; a guest host never calls it.
pub trait PathPolicy {
    /// `Err` when a read of `rel` is refused.
    fn check(&self, rel: &str) -> Result<()>;
    /// `Err` when a write to `rel` is refused.
    fn check_write(&self, rel: &str) -> Result<()>;
}

impl HostBinding {
    pub fn new(host: Rc<dyn ToolHost>, cwd: &Path, local: bool) -> Self {
        Self {
            host,
            cwd: cwd.to_path_buf(),
            local,
        }
    }

    /// This machine's filesystem and shell, at `cwd`.
    pub fn local(cwd: &Path, bash: &BashConfig) -> Self {
        Self::new(Rc::new(LocalHost::new(bash)), cwd, true)
    }

    pub fn host(&self) -> &dyn ToolHost {
        &*self.host
    }

    /// The directory on the host that a relative path resolves against.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// False when the files are on a guest. The macOS seatbelt sandbox and the local read scope
    /// describe this machine, so they only judge a local path.
    pub fn is_local(&self) -> bool {
        self.local
    }

    /// The sandbox's refusal for a path, on a local host only.
    pub fn check_read(&self, sandbox: &dyn PathPolicy, path: &str) -> Result<()> {
        if self.local {
            sandbox.check(path)
        } else {
            Ok(())
        }
    }

    /// The sandbox's refusal for a written path, on a local host only.
    pub fn check_write(&self, sandbox: &dyn PathPolicy, path: &str) -> Result<()> {
        if self.local {
            sandbox.check_write(path)
        } else {
            Ok(())
        }
    }
}

/// One `tools.host` value: which machine, and for ssh which guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSpec {
    Local,
    /// `user@host`, as [`RemoteSpec`] takes it.
    Ssh(String),
}

impl HostSpec {
    /// The value `tools.host`, `tools.hostDir` and a `tools.<name>.host` override carry. `local`
    /// or `ssh:user@host`.
    pub fn parse(text: &str) -> Result<Self> {
        if text == "local" {
            return Ok(Self::Local);
        }
        let Some(destination) = text.strip_prefix("ssh:") else {
            bail!("`{text}` is not a host: use `local` or `ssh:user@host`");
        };
        if destination.contains(':') || RemoteSpec::parse(&format!("{destination}:/")).is_none() {
            bail!("`{text}` does not name a guest: use `ssh:user@host`");
        }
        Ok(Self::Ssh(destination.to_owned()))
    }

    /// The value it was parsed from.
    pub fn as_config(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Ssh(destination) => format!("ssh:{destination}"),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }
}

/// The host settings a run's [`HostPlan`] is built from: `tools.host`, `tools.hostDir`, and the
/// override each tool names with `tools.<name>.host`. The settings layer fills it in the order a
/// run builds its tools; an override whose text is empty inherits `host`.
pub struct ToolHostSettings {
    pub host: String,
    pub host_dir: String,
    pub overrides: Vec<(ToolName, String)>,
}

/// The hosts a run's tools reach their work through: the configured default and the tools that
/// override it. Built once per run from `tools.host`, `tools.hostDir` and `tools.<name>.host`.
pub struct HostPlan {
    default: HostBinding,
    overrides: Vec<(ToolName, HostBinding)>,
}

impl HostPlan {
    /// Builds the plan for a run at `cwd`. `tools.hostDir` is the guest directory that stands in
    /// for `cwd` on an ssh host, and is required once any tool names one.
    pub fn build(tools: &ToolHostSettings, bash: &BashConfig, cwd: &Path) -> Result<Self> {
        let default_spec = HostSpec::parse(&tools.host)?;
        let mut overrides_spec = Vec::new();
        for (name, text) in &tools.overrides {
            if !text.trim().is_empty() {
                overrides_spec.push((*name, HostSpec::parse(text.trim())?));
            }
        }
        let dir = tools.host_dir.trim();
        let any_guest =
            !default_spec.is_local() || overrides_spec.iter().any(|(_, spec)| !spec.is_local());
        if any_guest && !dir.starts_with('/') {
            bail!("tools.hostDir must be an absolute guest directory when a tool runs on ssh");
        }
        let build = |spec: &HostSpec| -> Result<HostBinding> {
            Ok(match spec {
                HostSpec::Local => HostBinding::local(cwd, bash),
                HostSpec::Ssh(destination) => HostBinding::new(
                    Rc::new(SshHost::new(destination, Path::new(dir), &bash.remote)?),
                    Path::new(dir),
                    false,
                ),
            })
        };
        let default = build(&default_spec)?;
        let mut overrides = Vec::new();
        for (name, spec) in overrides_spec {
            if spec.as_config() != default_spec.as_config() {
                overrides.push((name, build(&spec)?));
            }
        }
        Ok(Self { default, overrides })
    }

    /// The binding `name` runs on: its own override when it has one, else the default.
    pub fn binding(&self, name: ToolName) -> HostBinding {
        self.overrides
            .iter()
            .find(|(tool, _)| *tool == name)
            .map(|(_, binding)| binding.clone())
            .unwrap_or_else(|| self.default.clone())
    }
}

/// This machine: `tokio`'s filesystem, and the configured shell.
pub struct LocalHost {
    bash: BashConfig,
}

impl LocalHost {
    pub fn new(bash: &BashConfig) -> Self {
        Self { bash: bash.clone() }
    }
}

impl ToolHost for LocalHost {
    fn describe(&self) -> String {
        "local".to_owned()
    }

    fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<u8>>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || local_read::read_local(&path)).await?
        })
    }

    fn read_window<'a>(
        &'a self,
        path: &'a Path,
        spec: LineWindowSpec,
    ) -> BoxFuture<'a, Result<LineWindow>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || local_read::read_window_local(&path, spec)).await?
        })
    }

    fn write_file<'a>(&'a self, path: &'a Path, bytes: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            let target = path.to_path_buf();
            let payload = bytes.to_vec();
            tokio::task::spawn_blocking(move || durable_write(&target, &payload))
                .await
                .with_context(|| format!("cannot write {}", path.display()))?
                .with_context(|| format!("cannot write {}", path.display()))?;
            Ok(())
        })
    }

    fn list_dir<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<DirEntry>>> {
        Box::pin(async move {
            let mut reader = tokio::fs::read_dir(path)
                .await
                .with_context(|| format!("cannot list {}", path.display()))?;
            let mut entries = Vec::new();
            while let Some(entry) = reader
                .next_entry()
                .await
                .with_context(|| format!("cannot list {}", path.display()))?
            {
                let kind = entry
                    .file_type()
                    .await
                    .map(|kind| kind_of(&kind))
                    .unwrap_or(FileKind::Other);
                entries.push(DirEntry {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    kind,
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<FileStat>>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || local_read::stat_local(&path)).await?
        })
    }

    fn remove_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            tokio::fs::remove_file(path)
                .await
                .with_context(|| format!("cannot remove {}", path.display()))
        })
    }

    fn spawn<'a>(&'a self, call: SpawnCall<'a>) -> BoxFuture<'a, Result<HostOutput>> {
        Box::pin(async move {
            let shell = crate::host::shell::resolve_shell(
                &self.bash.shell,
                |path| path.exists(),
                crate::host::shell::find_on_path,
            )?;
            let mut command = std::process::Command::new(&shell);
            command
                .args([self.bash.shell_flag.as_str(), call.command])
                .current_dir(call.cwd);
            run_child(command, call, std::process::Stdio::null(), None).await
        })
    }
}

fn kind_of(kind: &std::fs::FileType) -> FileKind {
    if kind.is_symlink() {
        FileKind::Symlink
    } else if kind.is_dir() {
        FileKind::Dir
    } else if kind.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    }
}

/// The window of a file held in memory: what a streamed [`ToolHost::read_window`] answers, computed
/// over the whole text at once.
fn window_of(path: &Path, bytes: &[u8], spec: LineWindowSpec) -> Result<LineWindow> {
    let mut window = LineWindowBuilder::new(path, spec);
    window.feed(bytes)?;
    window.finish()
}

/// Reads a file's bytes in pieces, one line in memory at a time: the head, the UTF-8 check over
/// every byte, and the kept lines. A line past the window is counted and never buffered.
struct LineWindowBuilder<'a> {
    path: &'a Path,
    spec: LineWindowSpec,
    head: Vec<u8>,
    /// The incomplete UTF-8 sequence the last piece ended inside, completed by the next one.
    carry: Vec<u8>,
    total_bytes: usize,
    /// Index of the line being read.
    line: usize,
    /// Bytes of the line being read so far.
    line_len: usize,
    /// The line's first `max_bytes + 4` bytes, while it is a window line. The 4 is the longest
    /// UTF-8 character: a character the cap tears is trimmed in `keep_line`, and what is left
    /// still runs past `max_bytes`.
    text: Vec<u8>,
    lines: Vec<String>,
    /// Bytes the kept lines take, separators included.
    kept_bytes: usize,
    first_line_len: usize,
    /// Index of the first line that overflowed `max_bytes`. That line and the one after it are
    /// kept; the lines after those are counted, not kept.
    overflow_at: Option<usize>,
}

impl<'a> LineWindowBuilder<'a> {
    fn new(path: &'a Path, spec: LineWindowSpec) -> Self {
        Self {
            path,
            spec,
            head: Vec::new(),
            carry: Vec::new(),
            total_bytes: 0,
            line: 0,
            line_len: 0,
            text: Vec::new(),
            lines: Vec::new(),
            kept_bytes: 0,
            first_line_len: 0,
            overflow_at: None,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<()> {
        let room = WINDOW_HEAD_BYTES - self.head.len();
        self.head.extend_from_slice(&chunk[..room.min(chunk.len())]);
        self.total_bytes += chunk.len();
        self.check_utf8(chunk)?;
        for (index, piece) in chunk.split(|&byte| byte == b'\n').enumerate() {
            if index > 0 {
                self.end_line()?;
            }
            self.line_len += piece.len();
            if self.in_window() {
                let room = (self.spec.max_bytes + 4).saturating_sub(self.text.len());
                self.text.extend_from_slice(&piece[..room.min(piece.len())]);
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<LineWindow> {
        if !self.carry.is_empty() {
            return Err(self.not_utf8());
        }
        self.end_line()?;
        Ok(LineWindow {
            head: self.head,
            lines: self.lines,
            first_line_len: self.first_line_len,
            total_lines: self.line,
            total_bytes: self.total_bytes,
        })
    }

    /// Checks the bytes as UTF-8 across the piece boundaries. A newline is ASCII, so it never falls
    /// inside a sequence and the check does not need the line structure.
    fn check_utf8(&mut self, chunk: &[u8]) -> Result<()> {
        let joined: Vec<u8>;
        let bytes: &[u8] = if self.carry.is_empty() {
            chunk
        } else {
            joined = [self.carry.as_slice(), chunk].concat();
            &joined
        };
        match from_utf8(bytes) {
            Ok(_) => self.carry.clear(),
            Err(error) if error.error_len().is_none() => {
                self.carry = bytes[error.valid_up_to()..].to_vec();
            }
            Err(_) => return Err(self.not_utf8()),
        }
        Ok(())
    }

    /// The window is the `keep` lines from `skip`, cut to the overflowing line and one line after
    /// it, so the text does not end on a bare newline.
    fn in_window(&self) -> bool {
        self.line >= self.spec.skip
            && self.line - self.spec.skip < self.spec.keep
            && self.overflow_at.is_none_or(|at| self.line <= at + 1)
    }

    fn end_line(&mut self) -> Result<()> {
        if self.line == self.spec.skip {
            self.first_line_len = self.line_len;
        }
        if self.in_window() {
            self.keep_line()?;
        }
        self.text.clear();
        self.line_len = 0;
        self.line += 1;
        Ok(())
    }

    fn keep_line(&mut self) -> Result<()> {
        let mut text = std::mem::take(&mut self.text);
        // Only the buffer's last character can be cut short; the stream check has passed the rest.
        // The buffer holds max_bytes + 4 bytes, so trimming a cut character still leaves more than
        // max_bytes.
        if let Err(error) = from_utf8(&text) {
            text.truncate(error.valid_up_to());
        }
        let text = String::from_utf8(text).map_err(|_| self.not_utf8())?;
        let shown = cut_visible(&text, self.spec.max_width);
        let separator = usize::from(!self.lines.is_empty());
        let size = separator + shown.len();
        if self.kept_bytes + size > self.spec.max_bytes {
            self.overflow_at.get_or_insert(self.line);
        } else {
            self.kept_bytes += size;
        }
        self.lines.push(shown.into_owned());
        Ok(())
    }

    fn not_utf8(&self) -> anyhow::Error {
        anyhow::anyhow!("{} is not valid UTF-8 text", self.path.display())
    }
}

/// `line` cut to `width` cells the way `read` cuts each line of a window. Width 0 keeps it whole.
fn cut_visible(line: &str, width: usize) -> Cow<'_, str> {
    if width == 0 {
        Cow::Borrowed(line)
    } else {
        truncate_visible(line, width)
    }
}

/// True when `s` is at most `width` visible cells. A cell is at least one byte, so a line no
/// longer than `width` bytes fits without scanning it.
pub fn fits(s: &str, width: usize) -> bool {
    s.len() <= width || visible_width(s) <= width
}

/// Visible width of `s` in cells, skipping ANSI escape sequences.
fn visible_width(s: &str) -> usize {
    let mut width = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            width += 1;
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c2 in chars.by_ref() {
                    if ('@'..='~').contains(&c2) {
                        break;
                    }
                }
            }
            Some('(') => {
                chars.next();
                chars.next();
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    width
}

/// Copy one ANSI escape sequence, the `ESC` already consumed, into `out`.
fn copy_escape(chars: &mut Peekable<Chars<'_>>, out: &mut String) {
    let Some(&kind) = chars.peek() else {
        return;
    };
    chars.next();
    out.push(kind);
    match kind {
        '[' => {
            for c in chars.by_ref() {
                out.push(c);
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        '(' => out.extend(chars.next()),
        _ => {}
    }
}

/// `s` cut to `width` visible cells, ending with `…`. A line that fits is returned unchanged.
/// A cut line keeps its escapes and gets a reset, so colour does not bleed past the cut.
pub fn truncate_visible(s: &str, width: usize) -> Cow<'_, str> {
    if fits(s, width) {
        return Cow::Borrowed(s);
    }
    let budget = width.saturating_sub(1);
    let mut out = String::new();
    let mut kept = 0;
    let mut saw_escape = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            saw_escape = true;
            copy_escape(&mut chars, &mut out);
        } else if kept < budget {
            out.push(c);
            kept += 1;
        } else {
            break;
        }
    }
    out.push('…');
    if saw_escape {
        out.push_str("\x1b[0m");
    }
    Cow::Owned(out)
}

/// The guest script that replaces the file at `quoted` with the stdin it is given, and that is the
/// only way a remote write publishes. The stdin goes to a hidden temp beside the target, and the
/// temp replaces the target only when it holds exactly `len` bytes: a dropped ssh delivers a short
/// stream and exits 0, so the size check is what keeps a torn file from being published. A symlink
/// is followed to its target, so the link survives. A guest that cannot resolve the link writes
/// the path in place, as `cat >` did. A directory target fails the write. The temp of an existing
/// target is created under umask 077 and takes the target's mode, so the new bytes are never
/// readable wider than the target. A new file's temp keeps the umask default.
fn replace_script(quoted: &str, token: &str, len: usize) -> String {
    format!(
        "P={quoted} && {{ R=\"$P\"; if [ -L \"$P\" ]; then R=$(readlink -f -- \"$P\") || R=; fi; \
         if [ -d \"$R\" ]; then false; elif [ -z \"$R\" ]; then cat > \"$P\"; else \
         T=\"$(dirname -- \"$R\")/.$(basename -- \"$R\").{token}.tmp\" && \
         if [ -e \"$R\" ]; then ( umask 077; cat > \"$T\" ); else cat > \"$T\"; fi && \
         [ \"$(wc -c < \"$T\")\" -eq {len} ] && \
         {{ [ ! -e \"$R\" ] || chmod \"$(stat -c %a \"$R\" 2>/dev/null || stat -f %Lp \"$R\")\" \"$T\"; }} && \
         mv -f \"$T\" \"$R\" || {{ rm -f \"$T\"; false; }}; fi; }}"
    )
}

/// One guest, reached through the ssh program and exit-marker policy in [`RemoteConfig`].
pub struct SshHost {
    spec: RemoteSpec,
    remote: RemoteConfig,
}

impl SshHost {
    /// `destination` is `user@host`; `dir` is the guest directory relative paths resolve in.
    pub fn new(destination: &str, dir: &Path, remote: &RemoteConfig) -> Result<Self> {
        let text = format!("{destination}:{}", dir.display());
        let spec = RemoteSpec::parse(&text)
            .with_context(|| format!("`{text}` is not a guest directory"))?;
        Ok(Self {
            spec,
            remote: remote.clone(),
        })
    }

    /// One ssh call running `script`, with `stdin` written to it. The guest's own exit status is
    /// ssh's, because the script's last command is the one that matters.
    async fn run(&self, script: &str, stdin: Option<&[u8]>) -> Result<HostOutput> {
        let mut command = Command::new(remote::binary(&self.remote));
        command
            .args(remote::ssh_args(&self.spec, script, &self.remote))
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("starting {}", remote::binary(&self.remote).display()))?;
        if let Some(bytes) = stdin {
            let mut pipe = child.stdin.take().context("guest stdin was not piped")?;
            pipe.write_all(bytes)
                .await
                .with_context(|| format!("writing to {}", self.describe()))?;
        }
        let output = child
            .wait_with_output()
            .await
            .with_context(|| format!("waiting for {}", self.describe()))?;
        Ok(HostOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: output.stderr,
            stop: HostStop::None,
            lease: None,
        })
    }

    /// The script for one filesystem operation, run inside the guest directory.
    fn script(&self, operation: &str) -> String {
        remote::in_dir(&self.spec, operation)
    }

    /// A guest error: the first line of its stderr, which is what it explains itself with.
    fn failure(&self, action: &str, path: &Path, output: &HostOutput) -> anyhow::Error {
        let detail = String::from_utf8_lossy(&output.stderr);
        let line = detail
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("no output");
        anyhow::anyhow!(
            "cannot {action} {} on {}: {line}",
            path.display(),
            self.describe()
        )
    }
}

impl ToolHost for SshHost {
    fn describe(&self) -> String {
        self.spec.destination()
    }

    fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            let script = self.script(&format!(
                "cat -- {}",
                shell_quote(&path.display().to_string())
            ));
            let output = self.run(&script, None).await?;
            if output.status != 0 {
                return Err(self.failure("read", path, &output));
            }
            Ok(output.stdout)
        })
    }

    fn write_file<'a>(&'a self, path: &'a Path, bytes: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let parent = path
                .parent()
                .map(|parent| {
                    format!(
                        "mkdir -p {} && ",
                        shell_quote(&parent.display().to_string())
                    )
                })
                .unwrap_or_default();
            let quoted = shell_quote(&path.display().to_string());
            let token = uuid::Uuid::new_v4().simple().to_string();
            let script = self.script(&format!(
                "{parent}{}",
                replace_script(&quoted, &token, bytes.len())
            ));
            let output = self.run(&script, Some(bytes)).await?;
            if output.status != 0 {
                return Err(self.failure("write", path, &output));
            }
            Ok(())
        })
    }

    fn list_dir<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Vec<DirEntry>>> {
        Box::pin(async move {
            let script = self.script(&format!(
                "ls -a1F -- {}",
                shell_quote(&path.display().to_string())
            ));
            let output = self.run(&script, None).await?;
            if output.status != 0 {
                return Err(self.failure("list", path, &output));
            }
            let mut entries = Vec::new();
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if line.is_empty() {
                    continue;
                }
                // `-F` marks the `.` and `..` entries as directories too, so the marker comes off
                // before they are skipped.
                let (name, kind) = split_ls_marker(line);
                if name == "." || name == ".." {
                    continue;
                }
                entries.push(DirEntry {
                    name: name.to_owned(),
                    kind,
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<FileStat>>> {
        Box::pin(async move {
            let quoted = shell_quote(&path.display().to_string());
            let script = self.script(&format!(
                "if [ -L {quoted} ]; then printf 'symlink'; elif [ -d {quoted} ]; then printf 'dir'; \
                 elif [ -f {quoted} ]; then printf 'file ' && wc -c < {quoted}; \
                 elif [ -e {quoted} ]; then printf 'other'; else exit {MISSING_STATUS}; fi"
            ));
            let output = self.run(&script, None).await?;
            if output.status == MISSING_STATUS {
                return Ok(None);
            }
            if output.status != 0 {
                return Err(self.failure("stat", path, &output));
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let text = text.trim();
            let (kind, len) = match text.split_once(' ') {
                Some((kind, len)) => (kind, len.trim().parse().unwrap_or(0)),
                None => (text, 0),
            };
            Ok(Some(FileStat {
                kind: match kind {
                    "dir" => FileKind::Dir,
                    "symlink" => FileKind::Symlink,
                    "file" => FileKind::File,
                    _ => FileKind::Other,
                },
                len,
            }))
        })
    }

    fn remove_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let script = self.script(&format!(
                "rm -f -- {}",
                shell_quote(&path.display().to_string())
            ));
            let output = self.run(&script, None).await?;
            if output.status != 0 {
                return Err(self.failure("remove", path, &output));
            }
            Ok(())
        })
    }

    fn spawn<'a>(&'a self, call: SpawnCall<'a>) -> BoxFuture<'a, Result<HostOutput>> {
        Box::pin(async move {
            let marker = remote::marker_name(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default(),
            );
            let spec = RemoteSpec::parse(&format!(
                "{}:{}",
                self.spec.destination(),
                call.cwd.display()
            ))
            .with_context(|| format!("`{}` is not a guest directory", call.cwd.display()))?;
            let grace_secs = call.grace_ms.div_ceil(1000).max(1);
            let script = remote::script(
                &spec,
                &with_exports(call.command, call.env),
                &marker,
                grace_secs,
                &self.remote,
            );
            let mut command = std::process::Command::new(remote::binary(&self.remote));
            command.args(remote::ssh_args(&spec, &script, &self.remote));
            // ssh's stdin is the lease: it stays open until the command ends (see `remote::script`).
            let exited: BoxFuture<'_, Option<i32>> =
                Box::pin(remote::read_exit_marker(&spec, &marker, &self.remote));
            let mut output =
                run_child(command, call, std::process::Stdio::piped(), Some(exited)).await?;
            if output.lease.is_none() {
                (output.lease, output.stderr) = take_lease(std::mem::take(&mut output.stderr));
            }
            if output.stop != HostStop::None || output.status == 0 {
                return Ok(output);
            }
            match remote::read_exit_marker(&spec, &marker, &self.remote).await {
                Some(status) => Ok(HostOutput { status, ..output }),
                None => Err(anyhow::anyhow!(
                    "guest {} did not run the command: ssh exited with {}: {}",
                    spec.destination(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("no output"),
                )),
            }
        })
    }
}

/// The `ls -F` marker after one listed name: `/` a directory, `@` a link, and `*`, `=` and `|`
/// the other kinds `-F` marks. The name is what precedes it.
fn split_ls_marker(line: &str) -> (&str, FileKind) {
    let Some(last) = line.chars().last() else {
        return (line, FileKind::Other);
    };
    let kind = match last {
        '/' => FileKind::Dir,
        '@' => FileKind::Symlink,
        '*' => return (&line[..line.len() - 1], FileKind::File),
        '=' | '|' => return (&line[..line.len() - 1], FileKind::Other),
        _ => return (line, FileKind::File),
    };
    (&line[..line.len() - 1], kind)
}

/// The stderr line prefix a guest script prints its lease state under.
const LEASE_PREFIX: &[u8] = b"lease: ";

/// The `lease: ` line a guest script prints on stderr, taken out of the stderr it returns. The
/// line is the first one with that prefix; the script prints it before the command runs, and any
/// ssh warning comes ahead of it.
fn take_lease(stderr: Vec<u8>) -> (Option<String>, Vec<u8>) {
    let mut offset = 0;
    for line in stderr.split_inclusive(|byte| *byte == b'\n') {
        if let Some(rest) = line.strip_prefix(LEASE_PREFIX) {
            let lease = String::from_utf8_lossy(rest).trim().to_owned();
            let mut kept = stderr[..offset].to_vec();
            kept.extend_from_slice(&stderr[offset + line.len()..]);
            return (Some(lease), kept);
        }
        offset += line.len();
    }
    (None, stderr)
}

/// Runs one prepared command: in a session of its own, killed when the tool call is cancelled or
/// reaches its timeout, with whatever it printed up to then. `stdin` is the command's standard
/// input; the child's end of a pipe is held here until the command ends, so a pipe that the
/// command's guest watches for EOF stays open.
async fn run_child(
    mut command: std::process::Command,
    mut call: SpawnCall<'_>,
    stdin: std::process::Stdio,
    guest_exit: Option<BoxFuture<'_, Option<i32>>>,
) -> Result<HostOutput> {
    command.envs(call.env.iter().map(|(key, value)| (key, value)));
    let mut command = new_session(command, 0, 0).context("starting the command")?;
    command
        .stdin(stdin)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().context("starting the command")?;
    let pgid = child
        .id()
        .and_then(Pgid::new)
        .context("the command has no process id")?;
    let _stdin = child.stdin.take();
    let mut group = GroupGuard::track(pgid);
    let chunks = call.chunks.take();
    let chunk_bytes = call.chunk_bytes.max(1);
    let collect = async move {
        match chunks {
            None => child
                .wait_with_output()
                .await
                .context("waiting for the command")
                .map(|output| Captured {
                    status: output.status,
                    stdout: output.stdout,
                    stderr: output.stderr,
                    lease: None,
                }),
            Some(chunks) => stream(&mut child, &chunks, chunk_bytes, call.excerpt_bytes).await,
        }
    };
    tokio::pin!(collect);
    let timeout = call.timeout.map(Duration::from_secs_f64);
    let mut deadline = timeout.map(|timeout| Box::pin(sleep(timeout)));
    let mut stop = HostStop::None;
    let mut guest_status: Option<i32> = None;
    let output = tokio::select! {
        joined = &mut collect => joined?,
        () = call.cancel.cancelled() => {
            kill_group(pgid);
            stop = HostStop::Aborted;
            (&mut collect).await?
        }
        () = until(&mut deadline) => {
            // A background child keeps the ssh process alive after the guest command exited, so
            // the guest's exit marker read before the kill is the only record of that exit.
            guest_status = match guest_exit {
                Some(exited) => exited.await,
                None => None,
            };
            stop = if guest_status.is_some() {
                HostStop::CutAtDeadline
            } else {
                HostStop::TimedOut
            };
            kill_group(pgid);
            (&mut collect).await?
        }
    };
    group
        .stop_stragglers(Duration::from_millis(call.grace_ms))
        .await;
    Ok(HostOutput {
        status: guest_status.unwrap_or_else(|| output.status.code().unwrap_or(1)),
        stdout: output.stdout,
        stderr: output.stderr,
        stop,
        lease: output.lease,
    })
}

/// What a command left once it ended. When its output was streamed, `stdout` is empty and
/// `stderr` is only the failure excerpt.
struct Captured {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    lease: Option<String>,
}

/// Reads a command's pipes to their ends while it runs. stdout goes to `chunks` as it arrives and is
/// not kept. stderr goes to `chunks` without its lease line, and only its last
/// `excerpt_bytes` are kept for the error text.
async fn stream(
    child: &mut Child,
    chunks: &Sender<Vec<u8>>,
    chunk_bytes: usize,
    excerpt_bytes: usize,
) -> Result<Captured> {
    let stdout = child
        .stdout
        .take()
        .context("the command's stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("the command's stderr was not piped")?;
    let wait = async { child.wait().await.context("waiting for the command") };
    let (status, (), (lease, stderr)) = tokio::try_join!(
        wait,
        pump_stdout(stdout, chunks, chunk_bytes),
        pump_stderr(stderr, chunks, chunk_bytes, excerpt_bytes),
    )?;
    Ok(Captured {
        status,
        stdout: Vec::new(),
        stderr,
        lease,
    })
}

async fn pump_stdout(
    mut pipe: ChildStdout,
    chunks: &Sender<Vec<u8>>,
    chunk_bytes: usize,
) -> Result<()> {
    let mut buf = vec![0u8; chunk_bytes];
    loop {
        let read = pipe
            .read(&mut buf)
            .await
            .context("reading the command's stdout")?;
        if read == 0 {
            return Ok(());
        }
        chunks
            .send(buf[..read].to_vec())
            .await
            .context("the output reader stopped")?;
    }
}

async fn pump_stderr(
    mut pipe: ChildStderr,
    chunks: &Sender<Vec<u8>>,
    chunk_bytes: usize,
    excerpt_bytes: usize,
) -> Result<(Option<String>, Vec<u8>)> {
    let mut buf = vec![0u8; chunk_bytes];
    let mut scan = LeaseScan::new();
    let mut tail = Vec::new();
    loop {
        let read = pipe
            .read(&mut buf)
            .await
            .context("reading the command's stderr")?;
        let sent = if read == 0 {
            scan.finish()
        } else {
            scan.feed(&buf[..read])
        };
        if !sent.is_empty() {
            tail.extend_from_slice(&sent);
            let excess = tail.len().saturating_sub(excerpt_bytes);
            tail.drain(..excess);
            chunks
                .send(sent)
                .await
                .context("the output reader stopped")?;
        }
        if read == 0 {
            return Ok((scan.lease, tail));
        }
    }
}

/// Takes the `lease: ` line out of a stderr stream as its bytes arrive. Only the current line is
/// held, and only while it can still be that line.
struct LeaseScan {
    line: Vec<u8>,
    candidate: bool,
    lease: Option<String>,
}

impl LeaseScan {
    fn new() -> Self {
        Self {
            line: Vec::new(),
            candidate: true,
            lease: None,
        }
    }

    /// The bytes of `bytes` that are not the lease line.
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &byte in bytes {
            if !self.candidate {
                out.push(byte);
                if byte == b'\n' {
                    self.candidate = self.lease.is_none();
                }
                continue;
            }
            self.line.push(byte);
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                if line.starts_with(LEASE_PREFIX) {
                    self.lease = Some(lease_text(&line));
                } else {
                    out.extend_from_slice(&line);
                }
                self.candidate = self.lease.is_none();
            } else if !(self.line.starts_with(LEASE_PREFIX) || LEASE_PREFIX.starts_with(&self.line))
            {
                out.append(&mut self.line);
                self.candidate = false;
            }
        }
        out
    }

    /// The held line at the end of the stream: the lease when it is one, else its bytes.
    fn finish(&mut self) -> Vec<u8> {
        let line = std::mem::take(&mut self.line);
        if line.starts_with(LEASE_PREFIX) {
            self.lease = Some(lease_text(&line));
            return Vec::new();
        }
        line
    }
}

fn lease_text(line: &[u8]) -> String {
    String::from_utf8_lossy(&line[LEASE_PREFIX.len()..])
        .trim()
        .to_owned()
}

/// Waits on a deadline that may not exist, for the `select!` arm that owns it.
async fn until(deadline: &mut Option<std::pin::Pin<Box<tokio::time::Sleep>>>) {
    match deadline {
        Some(deadline) => deadline.as_mut().await,
        None => std::future::pending().await,
    }
}

/// The command with the overlay exported first, so a variable reaches the guest's shell and every
/// child of it.
fn with_exports(command: &str, env: &[(String, String)]) -> String {
    if env.is_empty() {
        return command.to_owned();
    }
    let mut text = String::new();
    for (key, value) in env {
        text.push_str(&format!("export {key}={}; ", shell_quote(value)));
    }
    text.push_str(command);
    text
}
