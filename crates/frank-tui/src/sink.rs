//! The terminal output sink: every terminal write goes through one FIFO drained by a single writer
//! thread, so a stalled terminal never blocks the chat for good. One `flush` hands its whole buffer
//! to the writer as one chunk, and only that thread writes, so chunks never interleave. A `flush`
//! waits while more than `BACKLOG` bytes are unwritten and the terminal is still reading, so a slow
//! terminal holds the chat like a blocking write; once nothing has been written for `STALL` it stops
//! waiting. Past `MAX_PENDING` new chunks are dropped, and a SIGWINCH asks for a full repaint once
//! the terminal has read what was queued. Bytes sent only once (`write_once`) are never dropped at
//! the cap. Before the terminal is restored or left, the queue gets `QUIT_BUDGET` to drain; then
//! `discard_backlog` removes the frames still queued, so the restore follows the chunk being written.
//! A frame chunk carries its own synchronized-update begin and end, so the terminal paints it whole
//! and a chunk that is dropped or discarded takes both with it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The most stdout bytes that may wait behind unwritten ones before `flush` drops a chunk: the bound
/// on the repaintable bytes a stalled terminal can hold in the queue. A chunk queued on an empty queue
/// may be any size, and `write_once` bytes are queued past it.
const MAX_PENDING: usize = 4 * 1024 * 1024;

/// The most bytes one write hands the terminal before the writer records progress. Small enough that
/// a terminal reading above 512 B/s finishes a piece within `STALL`.
const PIECE: usize = 512;

/// Begin and end of a synchronized update (DEC private mode 2026). A terminal without it ignores both.
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// The most unwritten bytes a `flush` leaves behind without waiting, so a key echo is never far
/// behind the screen and the restore at quit is never far behind the frames.
const BACKLOG: usize = 4 * 1024;

const STALL_SECS: u64 = 1;
/// How long without a written piece makes the terminal count as stopped, so a `flush` stops waiting.
const STALL: Duration = Duration::from_secs(STALL_SECS);

const QUIT_BUDGET_SECS: u64 = 1;
/// How long after a quit starts the queued frames may take to be written before they are discarded.
/// Progress does not extend it.
pub(crate) const QUIT_BUDGET: Duration = Duration::from_secs(QUIT_BUDGET_SECS);

const EXIT_WAIT_MAX_SECS: u64 = 60;
/// The upper bound on the whole exit wait, however steadily the terminal reads.
const EXIT_WAIT_MAX: Duration = Duration::from_secs(EXIT_WAIT_MAX_SECS);

const EXIT_SAMPLE_MILLIS: u64 = 100;
/// How often a terminal that is not keeping up is looked at. A kernel queue refills in between, so
/// samples must be close to see it fall.
const EXIT_SAMPLE: Duration = Duration::from_millis(EXIT_SAMPLE_MILLIS);

/// A buffered terminal write: `write` appends, `flush` moves the whole buffer to the writer thread
/// as one chunk, and dropping a sink with unflushed bytes flushes them.
#[derive(Default)]
pub struct TtyOut {
    buf: Vec<u8>,
}

impl Write for TtyOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let chunk = std::mem::take(&mut self.buf);
        if chunk.is_empty() || crate::terminal::suspended() {
            return Ok(());
        }
        sink()?.enqueue(chunk)
    }
}

impl Drop for TtyOut {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Queues `bytes` for stderr in the same FIFO as the frames, so they keep their order and never
/// block the caller. The cap never drops them, and a failed stderr write is ignored.
pub fn write_stderr(bytes: Vec<u8>) {
    if let Ok(sink) = sink() {
        sink.push(&mut sink.lock(), Chunk::Stderr(bytes));
    }
}

/// Writes a last line of an exiting process to stderr through the queue, and waits for the terminal
/// to read what was written as long as the unread count keeps falling, at most `EXIT_WAIT_MAX`. It
/// gives up after `STALL` with no fall: a terminal that stopped reading loses its unread output, so
/// neither this call nor the kernel's drain at exit can hold the process.
pub fn write_exit_line(line: String) {
    let mut bytes = line.into_bytes();
    bytes.push(b'\n');
    write_stderr(bytes);
    if !terminal_read(Instant::now() + EXIT_WAIT_MAX) {
        abandon_output();
    }
}

const TERMINAL_FDS: [libc::c_int; 2] = [libc::STDOUT_FILENO, libc::STDERR_FILENO];

/// Whether `fd` is our terminal with another job in its foreground. Draining or flushing from the
/// background raises SIGTTOU, which stops the process, and a flush would discard the foreground
/// job's output.
fn in_background(fd: libc::c_int) -> bool {
    // SAFETY: tcgetpgrp only reads the descriptor's foreground group, and returns -1 on one that is
    // not our controlling terminal.
    let foreground = unsafe { libc::tcgetpgrp(fd) };
    // SAFETY: getpgrp only reads this process's group and cannot fail.
    foreground > 0 && foreground != unsafe { libc::getpgrp() }
}

/// Whether the terminal reads everything queued here and in the kernel by `end`, without `STALL`
/// passing with no fall in the unread count. `tcdrain` has no timeout, so a thread waits in it, and
/// the exit ends one that never returns.
fn terminal_read(end: Instant) -> bool {
    let (done, read) = std::sync::mpsc::channel();
    let waiting = thread::Builder::new()
        .name("tty-drain".to_owned())
        .spawn(move || {
            let written = drain_by(end);
            if written {
                for fd in TERMINAL_FDS {
                    if !in_background(fd) {
                        // SAFETY: tcdrain only waits on the descriptor, and fails at once on one that is no tty.
                        unsafe { libc::tcdrain(fd) };
                    }
                }
            }
            let _ = done.send(written);
        });
    if waiting.is_err() {
        return false;
    }
    let mut last = unread();
    let mut fell = Instant::now();
    loop {
        match read.recv_timeout(EXIT_SAMPLE.min(end.saturating_duration_since(Instant::now()))) {
            Ok(read) => return read,
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => {
                let now = unread();
                if now < last {
                    fell = Instant::now();
                }
                last = now;
                if fell.elapsed() >= STALL || Instant::now() >= end {
                    return false;
                }
            }
        }
    }
}

/// The bytes the terminal has not read: those queued here and those the kernel holds. The queued
/// bytes alone move only per `PIECE`, so the kernel queue shows a slow terminal reading inside a
/// piece. stdout and stderr are usually the same tty, so the larger kernel queue counts, not the sum.
fn unread() -> usize {
    let pending = started_sink().map_or(0, |sink| sink.lock().pending);
    let held = TERMINAL_FDS
        .into_iter()
        .filter(|&fd| !in_background(fd))
        .map(|fd| {
            let mut queued: libc::c_int = 0;
            // SAFETY: TIOCOUTQ only writes the descriptor's output queue size to the int passed, and
            // fails on a descriptor that is no tty.
            let status =
                unsafe { libc::ioctl(fd, libc::TIOCOUTQ, std::ptr::from_mut(&mut queued)) };
            if status == 0 {
                usize::try_from(queued).unwrap_or(0)
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0);
    pending + held
}

/// Drops the queued chunks and the terminal's unread output. The flush frees a writer blocked on
/// the full terminal, which then stops after its piece, so a second flush takes that piece too.
fn abandon_output() {
    let flush = || {
        for fd in TERMINAL_FDS {
            if !in_background(fd) {
                // SAFETY: tcflush only discards queued output, and fails on a descriptor that is no tty.
                unsafe { libc::tcflush(fd, libc::TCOFLUSH) };
            }
        }
    };
    if let Some(sink) = started_sink() {
        let mut state = sink.lock();
        state.abandoned = true;
        let queued: usize = state.queue.drain(..).map(|chunk| chunk.len()).sum();
        state.pending -= queued;
    }
    flush();
    drain_by(Instant::now() + STALL);
    flush();
}

/// Queues `bytes` for stdout in the same FIFO as the frames, past the cap: for bytes sent only once,
/// which a repaint cannot restore. `discard_backlog` keeps them. Each is sent once, so the memory they
/// hold is bounded. A failed sink discards them.
pub fn write_once(bytes: Vec<u8>) {
    let Ok(sink) = sink() else { return };
    let mut state = sink.lock();
    if !state.failed {
        sink.push(&mut state, Chunk::Once(bytes));
    }
}

/// Removes every queued frame, so what is queued next follows the chunk being written. Stderr and
/// `write_once` bytes stay. The caller restores or leaves the terminal, and a later entry draws every
/// cell again, so no repaint is owed for what is removed.
pub(crate) fn discard_backlog() {
    let Some(sink) = started_sink() else {
        return;
    };
    let mut state = sink.lock();
    let mut removed = 0;
    state.queue.retain(|chunk| {
        let frame = matches!(chunk, Chunk::Stdout(_));
        if frame {
            removed += chunk.len();
        }
        !frame
    });
    state.pending -= removed;
    state.lost = false;
    sink.ready.notify_all();
}

/// Waits until everything queued for the terminal is written, giving up only once `timeout` passes
/// with nothing written, so a slow terminal that still reads gets all of it and one already stopped
/// for `timeout` is not waited for again. Returns true when nothing is pending, including when the
/// terminal failed and its frames were discarded.
pub fn drain(timeout: Duration) -> bool {
    wait_empty(|state| state.last_progress + timeout)
}

/// Like `drain`, but gives up at `deadline` however much is being written.
pub(crate) fn drain_by(deadline: Instant) -> bool {
    wait_empty(|_| deadline)
}

fn wait_empty(deadline: impl Fn(&State) -> Instant) -> bool {
    let Some(sink) = started_sink() else {
        return true;
    };
    let mut state = sink.lock();
    while state.pending > 0 {
        let Some(left) = deadline(&state).checked_duration_since(Instant::now()) else {
            return false;
        };
        state = sink
            .ready
            .wait_timeout(state, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    true
}

enum Chunk {
    /// A flushed `TtyOut` buffer.
    Stdout(Vec<u8>),
    /// `write_once` bytes, written to stdout.
    Once(Vec<u8>),
    Stderr(Vec<u8>),
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Self::Stdout(bytes) | Self::Once(bytes) | Self::Stderr(bytes) => bytes.len(),
        }
    }
}

struct State {
    queue: VecDeque<Chunk>,
    pending: usize,
    failed: bool,
    /// The process is exiting on a terminal that stopped reading: the writer writes no more.
    abandoned: bool,
    /// A chunk was dropped at the cap, so the screen needs a full repaint.
    lost: bool,
    /// When the writer last finished a piece, or when bytes were last queued on an empty queue.
    last_progress: Instant,
}

struct Sink {
    state: Mutex<State>,
    ready: Condvar,
}

impl Sink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                pending: 0,
                failed: false,
                abandoned: false,
                lost: false,
                last_progress: Instant::now(),
            }),
            ready: Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `chunk` for stdout as one unit, then waits while more than `BACKLOG` bytes are
    /// unwritten and the writer has made progress within `STALL`. A chunk that would take the bytes
    /// already pending past `MAX_PENDING` is dropped and marks the screen for a repaint. A failed
    /// writer returns an error.
    fn enqueue(&self, mut chunk: Vec<u8>) -> io::Result<()> {
        // ratatui ends a draw by showing or hiding the cursor, in one flush with the changed cells.
        // Titles, clipboard writes and queries end otherwise and stay as they are.
        if chunk.ends_with(b"\x1b[?25h") || chunk.ends_with(b"\x1b[?25l") {
            chunk.splice(0..0, SYNC_BEGIN.iter().copied());
            chunk.extend_from_slice(SYNC_END);
        }
        let mut state = self.lock();
        if state.failed {
            return Err(write_failed());
        }
        if state.pending > 0 && state.pending + chunk.len() > MAX_PENDING {
            state.lost = true;
            return Ok(());
        }
        self.push(&mut state, Chunk::Stdout(chunk));
        while state.pending > BACKLOG && !state.failed {
            let Some(left) = STALL.checked_sub(state.last_progress.elapsed()) else {
                break;
            };
            state = self
                .ready
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        Ok(())
    }

    fn push(&self, state: &mut State, chunk: Chunk) {
        if state.abandoned {
            // A second exit line would leave unread output for the kernel to wait on.
            return;
        }
        if state.pending == 0 {
            // An idle terminal is not a stalled one.
            state.last_progress = Instant::now();
        }
        state.pending += chunk.len();
        state.queue.push_back(chunk);
        self.ready.notify_all();
    }

    /// Writes the queued chunks in order, one write and flush per `PIECE`, for the life of the
    /// process: stdout chunks to `out`, stderr chunks to fd 2. A stdout write error discards the
    /// rest of that chunk and the queued stdout chunks and fails the sink, so a hung-up tty never
    /// hangs a waiter. When the queue empties after a dropped chunk, SIGWINCH makes the chat repaint
    /// the whole screen.
    fn run<W: Write>(&self, mut out: W) {
        // SAFETY: fd 2 stays open for the life of the process, and `ManuallyDrop` never closes it.
        // Writing it directly takes no std stderr lock, so a stalled write here blocks no `eprintln!`.
        let mut err = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDERR_FILENO) });
        loop {
            let chunk = {
                let mut state = self.lock();
                loop {
                    if let Some(chunk) = state.queue.pop_front() {
                        break chunk;
                    }
                    state = self
                        .ready
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let (bytes, stderr) = match &chunk {
                Chunk::Stdout(bytes) | Chunk::Once(bytes) => (bytes, false),
                Chunk::Stderr(bytes) => (bytes, true),
            };
            for piece in bytes.chunks(PIECE) {
                let written = if stderr {
                    // A goodbye that cannot be written must not fail the frames or the run.
                    let _ = err.write_all(piece);
                    Ok(())
                } else {
                    out.write_all(piece).and_then(|()| out.flush())
                };
                let mut state = self.lock();
                if written.is_err() || state.abandoned {
                    state
                        .queue
                        .retain(|chunk| matches!(chunk, Chunk::Stderr(_)));
                    // Counts the queue alone, so the rest of this chunk is no longer pending.
                    state.pending = state.queue.iter().map(Chunk::len).sum();
                    state.failed = true;
                    self.ready.notify_all();
                    break;
                }
                state.pending -= piece.len();
                state.last_progress = Instant::now();
                if state.pending == 0 && std::mem::take(&mut state.lost) {
                    // SAFETY: raising SIGWINCH only runs the resize handlers, and is ignored without one.
                    unsafe { libc::raise(libc::SIGWINCH) };
                }
                self.ready.notify_all();
            }
        }
    }
}

fn write_failed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "terminal output failed")
}

/// The one sink every `TtyOut` writes to, with its writer thread started on first use.
static SINK: OnceLock<io::Result<Arc<Sink>>> = OnceLock::new();

fn started_sink() -> Option<&'static Sink> {
    SINK.get()?.as_ref().ok().map(Arc::as_ref)
}

fn sink() -> io::Result<&'static Sink> {
    SINK.get_or_init(|| {
        let sink = Sink::new();
        let writer = Arc::clone(&sink);
        thread::Builder::new()
            .name("tty-out".to_owned())
            .spawn(move || writer.run(io::stdout()))?;
        Ok(sink)
    })
    .as_ref()
    .map(Arc::as_ref)
    .map_err(|error| io::Error::new(error.kind(), format!("spawning the terminal writer thread: {error}")))
}
