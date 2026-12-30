use std::fs::File;
use std::io::{self, Write};
use std::mem::{self, ManuallyDrop};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::process::Stdio;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
use std::thread;

use crate::keys::set_kitty_protocol_active;
use crate::osc::{keyboard_query, set_focus};
use crate::sink::{self, TtyOut};
use crate::tsp::{self, Scan};
use crate::tsp_flow;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::crossterm::cursor::{MoveDown, MoveTo, MoveToColumn, MoveUp, SetCursorStyle, Show};
use ratatui::crossterm::event;
use ratatui::crossterm::event::DisableBracketedPaste;
use ratatui::crossterm::event::DisableFocusChange;
use ratatui::crossterm::event::DisableMouseCapture;
use ratatui::crossterm::event::EnableBracketedPaste;
use ratatui::crossterm::event::EnableFocusChange;
use ratatui::crossterm::event::EnableMouseCapture;
use ratatui::crossterm::event::Event;
use ratatui::crossterm::event::KeyCode;
use ratatui::crossterm::event::KeyEventKind;
use ratatui::crossterm::event::KeyModifiers;
use ratatui::crossterm::event::KeyboardEnhancementFlags;
use ratatui::crossterm::event::PopKeyboardEnhancementFlags;
use ratatui::crossterm::event::PushKeyboardEnhancementFlags;
use ratatui::crossterm::execute;
use ratatui::crossterm::queue;
use ratatui::crossterm::style::Print;
use ratatui::layout::{Position, Size};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

static KEYBOARD_PUSHED: AtomicBool = AtomicBool::new(false);

static REAL_STDIN: AtomicI32 = AtomicI32::new(-1);

static MASTER: AtomicI32 = AtomicI32::new(-1);

/// The real tty's raw mode while a child editor has it cooked.
static REAL_RAW: Mutex<Option<libc::termios>> = Mutex::new(None);

/// The real tty's modes from the chat's first `enter`: the cooked mode the shell left it in, and the
/// raw mode `enable_raw_mode` set. A SIGTSTP puts the cooked mode back, and a SIGCONT the raw one.
#[derive(Clone, Copy)]
struct TtyModes {
    cooked: libc::termios,
    raw: libc::termios,
}
static TTY_MODES: Mutex<Option<TtyModes>> = Mutex::new(None);

/// Set while a SIGTSTP has restored the terminal, so a frame the chat draws in the meantime is
/// dropped instead of written over the shell's screen.
static SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Set by the SIGTSTP self-pipe; the key reader stops, restores and resumes the terminal.
static SUSPEND_SIGNALED: AtomicBool = AtomicBool::new(false);

/// The SIGTSTP self-pipe, and the write end the handler writes. The handler only wakes the key
/// reader, which does the restore and stop, so nothing unsafe runs in the signal handler.
static SUSPEND_WAKE: OnceLock<WakePipe> = OnceLock::new();
static SUSPEND_FD: AtomicI32 = AtomicI32::new(-1);

/// The SIGTSTP action restored when the chat gives up the terminal.
static SUSPEND_PREV: Mutex<Option<libc::sigaction>> = Mutex::new(None);

/// Keystrokes a startup query read before the pump existed: `install_splice` writes them into the pty first.
static HELD_INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

static PUMP_STOP: AtomicBool = AtomicBool::new(false);

/// The pump's wake pipe. `stop_pump` writes it, so the pump's blocked wait returns at once.
static PUMP_WAKE: OnceLock<WakePipe> = OnceLock::new();

/// The SIGWINCH self-pipe the key reader waits on. It is made once: signal-hook keeps the pipe's write end for the life of the process.
static RESIZE_WAKE: OnceLock<WakePipe> = OnceLock::new();

/// Set by the key reader when a byte it polled on fd 0 has a spent edge. The pump, the only writer of the master,
/// moves those bytes back into the master, so they are read again and their edge is fresh.
static STRANDED: AtomicBool = AtomicBool::new(false);

/// Bytes the pump had translated but not yet written when it stopped. Suspend stops the pump and resume starts a
/// new one on the same pty, so the new pump writes these first; quit drops them with the process.
static PUMP_QUEUE: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Where the input stream stands in a bracketed paste. It lives across a stop and restart like `PUMP_QUEUE`, so a
/// paste that a suspend splits is still a paste when the new pump reads its rest.
static PUMP_PASTE: Mutex<PasteState> = Mutex::new(PasteState {
    open: false,
    end: 0,
    start: 0,
});

/// Whether a pump thread is pumping, so a second `start_pump` call after the splice exists already
/// does not spawn a second reader of the real tty.
static PUMP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The screen a chat opened on. Every enter and leave path reads it, so a main-screen chat is
/// never pushed through `LeaveAlternateScreen`, whose escape would wipe the pane tmux captures.
static MAIN_SCREEN: AtomicBool = AtomicBool::new(false);

/// The row of the main screen's frame the cursor was left on by the last draw, -1 while unknown. The terminal keeps
/// the cursor on that line through a resize, so `resize_viewport` finds the old frame's top from it.
static CARET_ROW: AtomicI32 = AtomicI32::new(-1);

/// A backend that rewrites 24-bit colours to the nearest xterm-256 index on a terminal that does
/// not advertise true colour, and draws every other colour unchanged.
pub struct PaletteBackend<B> {
    inner: B,
    cells: Vec<(u16, u16, Cell)>,
}

impl<B> PaletteBackend<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            cells: Vec::new(),
        }
    }
}

impl<B: Write> Write for PaletteBackend<B> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<B: Backend> Backend for PaletteBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        if crate::color::truecolor() {
            return self.inner.draw(content);
        }
        let mut cells = std::mem::take(&mut self.cells);
        cells.clear();
        for (x, y, cell) in content {
            let mut copy = cell.clone();
            // A kitty placeholder's fg colour carries the image id, so quantizing it would drop the
            // picture on a terminal that still speaks kitty graphics via KITTY_WINDOW_ID without
            // advertising true colour.
            if !crate::kitty_image::is_placeholder(copy.symbol()) {
                copy.fg = crate::color::palette_colour(copy.fg);
                copy.bg = crate::color::palette_colour(copy.bg);
            }
            cells.push((x, y, copy));
        }
        let result = self
            .inner
            .draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)));
        self.cells = cells;
        result
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

/// The ratatui terminal the chat draws on: the crossterm backend writes into the output sink.
pub type Tui = ratatui::Terminal<PaletteBackend<CrosstermBackend<TtyOut>>>;

/// Which screen the chat opens on, decided by the chat's `[chat]` settings from the single call
/// site that enters the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// The alternate screen buffer. A quit restores whatever it covered.
    Alternate,
    /// The main screen. The transcript keeps the terminal's own scrollback past a quit.
    Main,
}

/// The reader a child editor has to stop before it reads the terminal itself. Each reader carries
/// its own flags, so a reader still blocked in `event::read` when the join times out never has them
/// cleared under it by the next `spawn_reader`.
static READER: Mutex<Option<Arc<Reader>>> = Mutex::new(None);

struct Reader {
    stop: AtomicBool,
    done: AtomicBool,
    wake: WakePipe,
}

/// A pipe one thread blocks on beside its tty, so another thread wakes it with one byte. Both ends
/// are close-on-exec and non-blocking, and the descriptors close when the pipe drops.
struct WakePipe {
    read: OwnedFd,
    write: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe writes.
        check(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
        // SAFETY: pipe succeeded, so both descriptors are new and owned by nothing else.
        let pipe = unsafe {
            Self {
                read: OwnedFd::from_raw_fd(fds[0]),
                write: OwnedFd::from_raw_fd(fds[1]),
            }
        };
        for fd in [pipe.read.as_raw_fd(), pipe.write.as_raw_fd()] {
            // SAFETY: `fd` is open and owned by `pipe`.
            check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
            check(unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) })?;
        }
        Ok(pipe)
    }

    /// Makes a blocked `wait_input` return. A full pipe already holds a wake, so a failed write loses nothing.
    fn wake(&self) {
        // SAFETY: writes one byte from a live array to the open write end.
        let _ = unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }

    /// Empties the pipe, so the next wait blocks until another wake.
    fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: `buf` is valid for its length, and the non-blocking read returns at once when the pipe is empty.
        while unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {
        }
    }
}

const HELD_PREFIX_MS: libc::c_int = 20;

/// The poll events that mean the tty hung up, failed or was closed.
const HANGUP_EVENTS: libc::c_short = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

const PUMP_JOIN_MS: libc::c_int = 1000;

const READER_JOIN_MS: libc::c_int = 1000;

/// The longest the key reader waits on a stranded key: fd 0 reports input crossterm does not read (a spent edge, see
/// `spawn_reader`), so the reader waits on its wake pipe and the resize pipe for this long, then polls again. Waiting on
/// fd 0 there would return at once and spin. 1000 ms is one wakeup a second.
const IDLE_WAIT_MS: libc::c_int = 1000;

/// How long the reader and the pump wait after a poll or read error before they try again.
const POLL_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// How long the pump waits for the pty master to take bytes before it takes back what fd 0 holds (`flush`).
/// Crossterm reads fd 0 well within this on a live tty, so the take-back only happens when it has stalled.
const PTY_RETRY_MS: libc::c_int = 100;

/// The most stranded bytes one take-back moves out of fd 0. A pty holds about a kilobyte, so this bounds the
/// drain if the terminal keeps writing while it is drained.
const STRANDED_MAX_BYTES: usize = 64 * 1024;

/// Waits for queued terminal output to reach the terminal, giving up once the pump's join timeout
/// passes with nothing written.
pub fn drain_output() -> bool {
    sink::drain(Duration::from_millis(PUMP_JOIN_MS as u64))
}

/// Executes one crossterm command through the output sink: the command's escapes are one chunk.
fn execute_out(command: impl ratatui::crossterm::Command) -> io::Result<()> {
    let mut out = TtyOut::default();
    execute!(out, command)
}

/// Queues one command of a restore past `sink::discard_backlog`, which would remove a frame.
fn execute_once(command: impl ratatui::crossterm::Command) -> io::Result<()> {
    let mut bytes = Vec::new();
    execute!(bytes, command)?;
    sink::write_once(bytes);
    Ok(())
}

/// Clears canonical input and echo on the real tty before the chat's startup work runs, so keys typed
/// right after the launch are read by the chat and not echoed by the kernel. The mode is saved and restored
/// by `disarm`, or on drop when the start fails or panics first. Output processing stays on, so text printed
/// during startup keeps its line breaks. Raw mode is entered later by `start`, which records the restored mode.
pub struct EarlyRaw {
    saved: Option<libc::termios>,
}

/// Switches the real tty to no-echo, unbuffered input (`TCSANOW`, so typed input is not flushed). A stdin
/// that is not a tty has no echo to stop, so the guard then does nothing.
pub fn early_raw() -> io::Result<EarlyRaw> {
    // SAFETY: isatty only inspects the validity and type of the descriptor.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } == 0 {
        return Ok(EarlyRaw { saved: None });
    }
    // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr, which fills it.
    let mut saved: libc::termios = unsafe { mem::zeroed() };
    check(unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) })?;
    let mut quiet = saved;
    quiet.c_lflag &= !(libc::ICANON | libc::ECHO);
    check(unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) })?;
    Ok(EarlyRaw { saved: Some(saved) })
}

impl EarlyRaw {
    /// Puts the tty's mode back as `early_raw` found it. The guard is spent after this.
    pub fn disarm(mut self) {
        self.restore();
    }

    fn restore(&mut self) {
        if let Some(saved) = self.saved.take() {
            // SAFETY: `saved` came from tcgetattr on stdin, and TCSANOW only sets the mode back.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &saved) };
        }
    }
}

impl Drop for EarlyRaw {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Restores the terminal however `run_chat` ends: a normal return, an error, or an unwinding panic.
pub struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        leave_terminal();
    }
}

/// Turns bracketed paste on, so a paste arrives as one `Event::Paste` rather than an Enter per line.
/// `leave_terminal` turns it off.
pub fn enable_paste() -> io::Result<()> {
    execute_out(EnableBracketedPaste)
}

pub fn leave_terminal() {
    let frames_by = Instant::now() + sink::QUIT_BUDGET;
    stop_pump();
    reset_paste();
    leave_screen();
    // The main screen keeps the last frame, so the shell prompt needs a row of its own below it.
    // Raw mode is still on, so the line break is `\r\n`.
    if MAIN_SCREEN.load(Ordering::SeqCst)
        && let Ok((_, rows)) = ratatui::crossterm::terminal::size()
    {
        let _ = execute_once(MoveTo(0, rows.saturating_sub(1)));
        let _ = execute_once(Print("\r\n"));
    }
    let real = REAL_STDIN.swap(-1, Ordering::SeqCst);
    let master = MASTER.swap(-1, Ordering::SeqCst);
    // The pump can still be inside a write when the join gives up, so close only once it has left its loop;
    // otherwise the fd stays open for that write and the process exit closes it.
    if master >= 0 && !PUMP_ACTIVE.load(Ordering::SeqCst) {
        // SAFETY: `master` is the pty master `install_splice` leaked, and the pump that wrote to it has left its loop.
        unsafe { libc::close(master) };
    }
    if real >= 0 {
        // SAFETY: `real` is the owned dup from `install_splice`. dup2 and close touch only that fd.
        unsafe {
            libc::dup2(real, libc::STDIN_FILENO);
            libc::close(real);
        }
    }
    restore_quietly(frames_by);
}

/// The shape the terminal draws for the cursor. It is the terminal's own vocabulary, so a caller
/// with its own mode names (`VimMode::Insert`) maps once, where the two meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Bar,
    Block,
}

/// Sets the terminal's own cursor shape: a bar while the input takes text, a block while vim holds
/// it in Normal or Visual mode. Written on every frame, so no state has to track the terminal.
pub fn set_cursor_shape(shape: CursorShape) {
    let style = match shape {
        CursorShape::Bar => SetCursorStyle::SteadyBar,
        CursorShape::Block => SetCursorStyle::SteadyBlock,
    };
    let _ = execute_out(style);
}

/// `ratatui::restore` reports a failed write on stderr, and a write to a tty that hung up fails,
/// so the report panics on the very shutdown the report is for. The two calls it makes are the
/// whole of it: nothing reads the error, and a tty that is gone is left in no raw mode anyway.
/// Queued output is drained before the terminal changes state; frames still unwritten at `frames_by`
/// are discarded, so a slow terminal cannot hold the restore. The rest is drained before the state
/// change and again after the leave sequence is queued.
fn restore_quietly(frames_by: Instant) {
    if !sink::drain_by(frames_by) {
        sink::discard_backlog();
        drain_output();
    }
    let _ = ratatui::crossterm::terminal::disable_raw_mode();
    if !MAIN_SCREEN.load(Ordering::SeqCst) {
        let _ = execute_once(ratatui::crossterm::terminal::LeaveAlternateScreen);
    }
    drain_output();
}

/// Leaves the alternate screen for the main one mid-run, for a chat whose inline native surface is
/// on the main screen. The flag is set first, so a child editor's resume (`enter`) and the exit
/// restore (`restore_quietly`) stay on the main screen.
pub fn leave_alternate_screen() -> io::Result<()> {
    MAIN_SCREEN.store(true, Ordering::SeqCst);
    execute_out(ratatui::crossterm::terminal::LeaveAlternateScreen)
}

/// Enters the terminal the way `ratatui::try_init` does: raw mode on and the ratatui panic hook
/// armed, with the screen chosen by the chat's settings. The alternate screen keeps the old path.
/// A main-screen viewport is a fixed viewport the terminal's own height wide, so the frame the
/// chat draws fills the pane as the alternate screen did and every row of it stays in scrollback
/// when the chat ends. pi's `tuiMode = "regular"`.
pub fn start(screen: Screen) -> io::Result<Tui> {
    MAIN_SCREEN.store(screen == Screen::Main, Ordering::SeqCst);
    enter()
}

/// Turns raw mode on and, on the first `enter` (while fd 0 is still the real tty), remembers the
/// cooked mode it replaced and the raw mode it set, for the SIGTSTP/SIGCONT stop and continue.
fn enable_raw_saving_modes() -> io::Result<()> {
    let first = REAL_STDIN.load(Ordering::SeqCst) < 0;
    // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr.
    let mut cooked: libc::termios = unsafe { mem::zeroed() };
    let have_cooked = first && unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut cooked) } == 0;
    ratatui::crossterm::terminal::enable_raw_mode()?;
    if have_cooked {
        let mut raw: libc::termios = unsafe { mem::zeroed() };
        // SAFETY: same out-buffer as above; raw mode was just set on fd 0.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut raw) } == 0 {
            *TTY_MODES.lock().unwrap_or_else(PoisonError::into_inner) = Some(TtyModes { cooked, raw });
        }
    }
    Ok(())
}

/// Enters the terminal for the screen `start` recorded. `resume` after a child editor comes here:
/// the chat does not change its screen mid-run. The alternate-screen path does what
/// `ratatui::try_init` does, with the crossterm backend writing through the output sink.
fn enter() -> io::Result<Tui> {
    if !MAIN_SCREEN.load(Ordering::SeqCst) {
        set_panic_hook();
        enable_raw_saving_modes()?;
        execute_out(ratatui::crossterm::terminal::EnterAlternateScreen)?;
        return ratatui::Terminal::new(PaletteBackend::new(CrosstermBackend::new(
            TtyOut::default(),
        )));
    }
    // Raw mode lands on fd 0, so it runs while fd 0 is still the pane's tty: the pump reads that
    // tty for the chat's whole life, and a raw tty is what keeps the keys unbuffered and unechoed.
    // The splice comes before the terminal is built, so stdin is the pty the pump feeds when
    // crossterm's event source registers on it. Built before the splice, the source registers on
    // the pane tty and the pump drains every byte before the reader sees one.
    enable_raw_saving_modes()?;
    install_splice()?;
    let (cols, rows) = ratatui::crossterm::terminal::size()?;
    // Raw mode turns off OPOST, so each line break is `\r\n`. The rows-1 breaks put the cursor on
    // the bottom row and scroll what was on screen into scrollback, so the fixed viewport at row 0
    // covers the whole screen.
    let mut out = TtyOut::default();
    out.write_all(
        "\r\n"
            .repeat(usize::from(rows.saturating_sub(1)))
            .as_bytes(),
    )?;
    out.flush()?;
    set_panic_hook();
    CARET_ROW.store(-1, Ordering::SeqCst);
    main_viewport(ratatui::layout::Rect::new(0, 0, cols, rows))
}

/// The main screen's terminal: a fixed viewport over `area`, built without writing to the tty or asking it anything.
fn main_viewport(area: ratatui::layout::Rect) -> io::Result<Tui> {
    ratatui::Terminal::with_options(
        PaletteBackend::new(CrosstermBackend::new(TtyOut::default())),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(area),
        },
    )
}

/// Leaves the main screen's cursor on a row `resize_viewport` knows: `caret` where the frame has one, else the frame's
/// last row, since a draw with no cursor hides it wherever its last write ended. Call it after every draw.
pub fn park_cursor(terminal: &mut Tui, caret: Option<(u16, u16)>) -> io::Result<()> {
    if !MAIN_SCREEN.load(Ordering::SeqCst) {
        return Ok(());
    }
    let at = caret.unwrap_or((0, terminal.get_frame().area().height.saturating_sub(1)));
    terminal.backend_mut().set_cursor_position(at)?;
    CARET_ROW.store(i32::from(at.1), Ordering::SeqCst);
    Ok(())
}

/// Moves the chat to the terminal's new size and erases what was drawn at the old one, so the next draw writes a
/// whole frame.
///
/// The alternate screen keeps no scrollback, so `Terminal::resize` does it there. On the main screen that call
/// erases from the top left (and the whole screen when the width shrinks), which tmux and other terminals answer by
/// copying the screen into scrollback: one more copy of the chat on every resize. A terminal that grows taller first
/// pulls scrollback back onto the top rows and moves the old frame and the cursor down below them. So the cursor
/// climbs from where `park_cursor` left it to the old frame's top and erases from there down, never from the top
/// left while the old frame is on screen. The closing erase from the top left then hands the pulled rows back to
/// scrollback. With the cursor's row unknown, as after a child editor, each row the frame cannot have pulled is
/// erased on its own.
pub fn resize_viewport(terminal: &mut Tui) -> io::Result<()> {
    let size = terminal.size()?;
    let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
    let row = u16::try_from(CARET_ROW.swap(-1, Ordering::SeqCst));
    if !MAIN_SCREEN.load(Ordering::SeqCst) {
        return terminal.resize(area);
    }
    let pulled = size
        .height
        .saturating_sub(terminal.get_frame().area().height);
    let backend = terminal.backend_mut();
    if let Ok(row) = row {
        // `CSI 0 A` moves up one row, so a cursor already on the frame's top does not move at all.
        if row > 0 {
            queue!(backend, MoveUp(row))?;
        }
        queue!(backend, MoveToColumn(0))?;
        // The first row is erased on its own: an erase to the end from the top left is what copies the screen.
        backend.clear_region(ClearType::CurrentLine)?;
        queue!(backend, MoveDown(1))?;
        backend.clear_region(ClearType::AfterCursor)?;
    } else {
        for y in pulled..size.height {
            backend.set_cursor_position((0, y))?;
            backend.clear_region(ClearType::CurrentLine)?;
        }
    }
    backend.set_cursor_position((0, 0))?;
    backend.clear_region(ClearType::AfterCursor)?;
    *terminal = main_viewport(area)?;
    Ok(())
}

/// The panic hook `ratatui::try_init` installs, restoring through `restore_quietly` so a
/// main-screen chat does not leave the alternate screen on a panic. `resume` enters again after
/// every suspend, so it is installed once per process: each install would wrap the one before it.
fn set_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_quietly(Instant::now() + sink::QUIT_BUDGET);
            hook(info);
        }));
    });
}

/// The tty the input pump reads: the saved real stdin once `spawn_reader` has spliced it, and the
/// process's stdin before that. `None` when stdin is not a tty, so nothing can hang up on it.
pub fn tty_fd() -> Option<libc::c_int> {
    let saved = REAL_STDIN.load(Ordering::SeqCst);
    let fd = if saved >= 0 {
        saved
    } else {
        libc::STDIN_FILENO
    };
    // SAFETY: isatty only inspects the validity and type of the descriptor.
    (unsafe { libc::isatty(fd) } != 0).then_some(fd)
}

/// Stops the pump before anything touches its fds: on macOS closing an fd with a read in flight
/// waits for that read, so the close returns only on the next key and quit hangs.
fn stop_pump() {
    PUMP_STOP.store(true, Ordering::SeqCst);
    if let Some(wake) = PUMP_WAKE.get() {
        wake.wake();
    }
    if REAL_STDIN.load(Ordering::SeqCst) >= 0 {
        wait_until(|| !PUMP_ACTIVE.load(Ordering::SeqCst), PUMP_JOIN_MS);
    }
}

fn leave_screen() {
    if KEYBOARD_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute_once(PopKeyboardEnhancementFlags);
        set_kitty_protocol_active(false);
    }
    let _ = execute_once(DisableMouseCapture);
    let _ = execute_once(DisableBracketedPaste);
    let _ = execute_once(DisableFocusChange);
    set_focus(None);
    let _ = execute_once(SetCursorStyle::DefaultUserShape);
    // ratatui shows the cursor in a `TtyOut` chunk when its terminal drops, which the discard removes.
    let _ = execute_once(Show);
}

/// Whether the reader forwards an event to the chat: key presses and repeats, resizes, pastes and
/// mouse events.
fn wanted(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::Resize(..) => true,
        Event::Paste(_) => true,
        Event::Mouse(_) => true,
        _ => false,
    }
}

/// Records a focus event where it is read, so it counts whichever loop runs and also inside a key
/// burst. The chat never sees the event itself (`wanted`).
fn note_focus(event: &Event) {
    match event {
        Event::FocusGained => set_focus(Some(true)),
        Event::FocusLost => set_focus(Some(false)),
        _ => {}
    }
}

/// The character of a key that types it: a press or repeat with no modifier but Shift.
fn plain_char(event: &Event) -> Option<char> {
    match event {
        Event::Key(key)
            if key.kind != KeyEventKind::Release
                && key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
        {
            match key.code {
                KeyCode::Char(c) => Some(c),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The next event already waiting in the terminal, without blocking.
fn next_ready() -> Option<Event> {
    match event::poll(Duration::ZERO) {
        Ok(true) => event::read().ok().inspect(note_focus),
        _ => None,
    }
}

/// Joins a run of plain keys that arrived without bracketed paste into one `Event::Paste` when the
/// run is longer than the paste marker size, so the chat marks it as a paste. A shorter run is
/// returned key by key, as typed. The run starts at `first` and takes events from `next` while it
/// holds fewer than `max_bytes` bytes. The first event that is not a plain key and is wanted ends
/// the run and is returned after it; unwanted events are dropped. `marker_chars` is the
/// `tui.pasteMarkerChars` setting.
pub fn burst(
    first: Event,
    max_bytes: usize,
    marker_chars: usize,
    mut next: impl FnMut() -> Option<Event>,
) -> Vec<Event> {
    let Some(c) = plain_char(&first) else {
        return vec![first];
    };
    let mut text = String::from(c);
    let mut chars = 1;
    let mut keys = vec![first];
    let mut tail = None;
    while text.len() < max_bytes {
        let Some(event) = next() else {
            break;
        };
        if let Some(c) = plain_char(&event) {
            text.push(c);
            chars += 1;
            if marker_chars == 0 || chars <= marker_chars {
                keys.push(event);
            } else {
                keys.clear();
            }
        } else if wanted(&event) {
            tail = Some(event);
            break;
        }
    }
    let mut out = if marker_chars > 0 && chars > marker_chars {
        vec![Event::Paste(text)]
    } else {
        keys
    };
    out.extend(tail);
    out
}

/// `event::read` blocks, so the reader is its own thread. It waits on the tty, its wake pipe and the SIGWINCH pipe,
/// and only a stranded key bounds that wait (`IDLE_WAIT_MS`), so `suspend` can stop it before a child editor reads the terminal, and a
/// poll error backs off and retries. `burst_max_bytes` is the `tui.keyBurstMaxBytes` setting: the
/// most bytes of unbracketed plain keys one paste may hold. `marker_chars` is `tui.pasteMarkerChars`.
/// `native_surface` is `chat.nativeSurface`, passed on to the keyboard query.
pub fn spawn_reader(
    tx: mpsc::UnboundedSender<Event>,
    timeout: Duration,
    burst_max_bytes: usize,
    marker_chars: usize,
    native_surface: bool,
) -> io::Result<()> {
    let wake = WakePipe::new()?;
    let resize = resize_wake()?;
    let suspend = suspend_wake()?;
    let reader = Arc::new(Reader {
        stop: AtomicBool::new(false),
        done: AtomicBool::new(false),
        wake,
    });
    *READER.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&reader));
    // The splice first: the pump (restarted on resume) forwards the reply into the fd 0 that
    // `keyboard_query` reads, and crossterm's reader registers that fd when the reader thread polls.
    install_splice()?;
    let answered = keyboard_query(timeout, native_surface);
    // `leave_screen` turns it off, on exit and on suspend.
    let _ = execute_out(EnableFocusChange);
    let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
    if execute_out(PushKeyboardEnhancementFlags(flags)).is_ok() {
        KEYBOARD_PUSHED.store(true, Ordering::SeqCst);
        if answered {
            set_kitty_protocol_active(true);
        }
    }
    thread::spawn(move || {
        'read: while !reader.stop.load(Ordering::SeqCst) {
            if SUSPEND_SIGNALED.swap(false, Ordering::SeqCst) {
                if suspend_for_signal().is_err() {
                    SUSPENDED.store(false, Ordering::SeqCst);
                }
                let _ = tx.send(Event::Resize(0, 0));
                continue;
            }
            match event::poll(Duration::ZERO) {
                Ok(true) => {}
                // Crossterm holds no event, so wait with no timer on the pty it reads, the wake pipe and the SIGWINCH
                // pipe: a resize wakes this thread, and the next poll reports it. fd 0 is watched only when the splice
                // put the pty on it; otherwise crossterm reads /dev/tty and fd 0 is not its input.
                Ok(false) => {
                    let watch = if MASTER.load(Ordering::SeqCst) >= 0 {
                        libc::STDIN_FILENO
                    } else {
                        -1
                    };
                    let revents = wait_input(watch, &reader.wake, Some(resize), Some(suspend), -1);
                    if revents & HANGUP_EVENTS != 0 {
                        break;
                    }
                    // Input on fd 0 that crossterm still does not report has a spent edge: a key typed behind an idle
                    // resize would stay unread until the next key. The pump takes those bytes back and writes them into
                    // the master, which raises a fresh edge, then wakes this reader. Waiting on fd 0 here would return at
                    // once and spin, so the reader waits on its wake pipe and the resize pipe alone.
                    if revents & libc::POLLIN != 0
                        && matches!(event::poll(Duration::ZERO), Ok(false))
                    {
                        STRANDED.store(true, Ordering::SeqCst);
                        if let Some(pump) = PUMP_WAKE.get() {
                            pump.wake();
                        }
                        wait_input(-1, &reader.wake, Some(resize), Some(suspend), IDLE_WAIT_MS);
                    }
                    continue;
                }
                Err(_) => {
                    thread::sleep(POLL_ERROR_BACKOFF);
                    continue;
                }
            }
            let event = match event::read() {
                Ok(event) => event,
                Err(_) => {
                    thread::sleep(POLL_ERROR_BACKOFF);
                    continue;
                }
            };
            note_focus(&event);
            if !wanted(&event) {
                continue;
            }
            for ev in burst(event, burst_max_bytes, marker_chars, next_ready) {
                if std::env::var_os("FRANK_START_TRACE").is_some() {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    eprintln!("[start] key read 0ms {now}");
                }
                if tx.send(ev).is_err() {
                    break 'read;
                }
            }
        }
        reader.done.store(true, Ordering::SeqCst);
    });
    Ok(())
}

/// Stops the reader and the pump and cooks the real terminal, so a child editor owns the keys and
/// the screen. Stdin stays the pty, so crossterm's reader registration survives for `resume`.
pub fn suspend() {
    disarm_suspend();
    if let Some(reader) = READER.lock().unwrap_or_else(PoisonError::into_inner).take() {
        reader.stop.store(true, Ordering::SeqCst);
        reader.wake.wake();
        wait_until(|| reader.done.load(Ordering::SeqCst), READER_JOIN_MS);
    }
    let frames_by = Instant::now() + sink::QUIT_BUDGET;
    stop_pump();
    leave_screen();
    restore_quietly(frames_by);
    let real = REAL_STDIN.load(Ordering::SeqCst);
    if real >= 0 {
        // `restore` just wrote the cooked mode onto stdin, which is the pty, so read it back from there.
        // SAFETY: zeroed termios are valid out-buffers; the calls touch only `real` and stdin.
        unsafe {
            let mut cooked: libc::termios = mem::zeroed();
            let mut raw: libc::termios = mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut cooked) == 0
                && libc::tcgetattr(real, &mut raw) == 0
            {
                *REAL_RAW.lock().unwrap_or_else(PoisonError::into_inner) = Some(raw);
                libc::tcsetattr(real, libc::TCSANOW, &cooked);
            }
        }
    }
}

/// Re-enters the terminal after `suspend`: raw mode back on the real tty, a fresh screen, paste on,
/// and a reader on `tx` that joins bursts of up to `burst_max_bytes` bytes.
pub fn resume(
    terminal: &mut Tui,
    tx: mpsc::UnboundedSender<Event>,
    timeout: Duration,
    burst_max_bytes: usize,
    marker_chars: usize,
    native_surface: bool,
) -> io::Result<()> {
    let real = REAL_STDIN.load(Ordering::SeqCst);
    if let Some(raw) = REAL_RAW
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        && real >= 0
    {
        // SAFETY: `real` is open and `raw` came from tcgetattr on it.
        unsafe { libc::tcsetattr(real, libc::TCSANOW, &raw) };
    }
    *terminal = enter()?;
    enable_paste()?;
    spawn_reader(tx, timeout, burst_max_bytes, marker_chars, native_surface)?;
    arm_suspend()?;
    Ok(())
}

/// Puts a pty on stdin once and starts the pump into it. Stdin keeps that pty for the life of the
/// chat: crossterm's reader registered the descriptor, and a dup2 over it drops the registration.
fn install_splice() -> io::Result<()> {
    if MASTER.load(Ordering::SeqCst) >= 0 {
        start_pump()?;
        return Ok(());
    }
    // SAFETY: `from_raw_fd` takes ownership of the new dup. Nothing else closes it.
    let real = unsafe { OwnedFd::from_raw_fd(check(libc::dup(libc::STDIN_FILENO))?) };
    let (master, slave) = raw_pty(real.as_raw_fd())?;
    // The pump writes the master without blocking: a full master is handled in `flush`, not by a stuck write.
    check(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
    check(unsafe { libc::dup2(slave.as_raw_fd(), libc::STDIN_FILENO) })?;
    drop(slave);
    REAL_STDIN.store(real.into_raw_fd(), Ordering::SeqCst);
    MASTER.store(master.into_raw_fd(), Ordering::SeqCst);
    let held = mem::take(&mut *HELD_INPUT.lock().unwrap_or_else(PoisonError::into_inner));
    PUMP_QUEUE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .splice(0..0, held);
    start_pump()?;
    Ok(())
}

/// Hands input a startup query read but did not own back to the key reader: written into the pty
/// when the splice is up, else held until `install_splice` writes it. Without this, a keystroke typed
/// in the first 250 ms (the keyboard query's window) is read by the query and dropped.
pub(crate) fn give_back_input(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    if MASTER.load(Ordering::SeqCst) < 0 {
        HELD_INPUT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        return Ok(());
    }
    // The pump is parked while the hand-back is queued. These bytes were read before anything the pump still
    // holds, so they go to the front of the queue.
    stop_pump();
    PUMP_QUEUE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .splice(0..0, bytes.iter().copied());
    start_pump()
}

/// The SIGWINCH self-pipe. signal-hook chains its write end behind crossterm's own SIGWINCH handler, so both run.
fn resize_wake() -> io::Result<&'static WakePipe> {
    if let Some(wake) = RESIZE_WAKE.get() {
        return Ok(wake);
    }
    let wake = WakePipe::new()?;
    signal_hook::low_level::pipe::register(libc::SIGWINCH, wake.write.try_clone()?)?;
    Ok(RESIZE_WAKE.get_or_init(|| wake))
}

/// The SIGTSTP self-pipe, made once. The handler only writes it; the key reader does the restore
/// and stop, so nothing unsafe runs in the signal handler.
fn suspend_wake() -> io::Result<&'static WakePipe> {
    if let Some(wake) = SUSPEND_WAKE.get() {
        return Ok(wake);
    }
    let wake = WakePipe::new()?;
    Ok(SUSPEND_WAKE.get_or_init(|| wake))
}

/// Whether a SIGTSTP has restored the terminal, so a new frame must not be written over the shell.
pub(crate) fn suspended() -> bool {
    SUSPENDED.load(Ordering::SeqCst)
}

/// The SIGTSTP handler: writes one byte to the self-pipe and returns. Async-signal-safe.
extern "C" fn suspend_handler(_signal: libc::c_int) {
    let fd = SUSPEND_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: one byte to a non-blocking pipe write end the process holds open.
        let _ = unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// Arms the SIGTSTP handler while the chat owns the terminal, saving the action it replaces.
/// `resume` arms it again after the external editor, whose own suspend and resume put the default
/// stop back.
pub fn arm_suspend() -> io::Result<()> {
    let wake = suspend_wake()?;
    let mut prev = SUSPEND_PREV.lock().unwrap_or_else(PoisonError::into_inner);
    if prev.is_some() {
        return Ok(());
    }
    SUSPEND_FD.store(wake.write.as_raw_fd(), Ordering::SeqCst);
    // SAFETY: zeroed sigaction is a valid out-value; sigemptyset fills its mask.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = suspend_handler as *const () as libc::sighandler_t;
    // SAFETY: action.sa_mask is a valid sigset_t to fill.
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    action.sa_flags = 0;
    // SAFETY: both pointers point to live, fully written sigaction values.
    let mut old: libc::sigaction = unsafe { mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGTSTP, &action, &mut old) } != 0 {
        SUSPEND_FD.store(-1, Ordering::SeqCst);
        return Err(io::Error::last_os_error());
    }
    *prev = Some(old);
    Ok(())
}

/// Puts SIGTSTP's previous action back. The shell and a child editor expect the default stop.
pub fn disarm_suspend() {
    let old = SUSPEND_PREV
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(old) = old {
        // SAFETY: `old` is the action read from sigaction when the handler was installed.
        unsafe { libc::sigaction(libc::SIGTSTP, &old, ptr::null_mut()) };
        SUSPEND_FD.store(-1, Ordering::SeqCst);
    }
}

/// Restores the terminal for a SIGTSTP stop, stops the process with SIGTSTP's default action, and
/// on SIGCONT enters the terminal again. The reader sends a resize afterwards so the chat repaints
/// the whole screen from scratch. Runs on the key reader thread, where blocking is allowed.
fn suspend_for_signal() -> io::Result<()> {
    SUSPENDED.store(true, Ordering::SeqCst);
    let frames_by = Instant::now() + sink::QUIT_BUDGET;
    if !sink::drain_by(frames_by) {
        sink::discard_backlog();
        drain_output();
    }
    let keyboard = KEYBOARD_PUSHED.load(Ordering::SeqCst);
    let kitty = crate::keys::is_kitty_protocol_active();
    stop_pump();
    leave_screen();
    // The main screen keeps its last frame, so the shell prompt gets a row of its own below it, as
    // `leave_terminal` does. Raw mode is still on, so the line break is `\r\n`.
    if MAIN_SCREEN.load(Ordering::SeqCst)
        && let Ok((_, rows)) = ratatui::crossterm::terminal::size()
    {
        let _ = execute_once(MoveTo(0, rows.saturating_sub(1)));
        let _ = execute_once(Print("\r\n"));
    } else {
        let _ = execute_once(ratatui::crossterm::terminal::LeaveAlternateScreen);
    }
    let saved = REAL_STDIN.load(Ordering::SeqCst);
    let tty = if saved >= 0 { saved } else { libc::STDIN_FILENO };
    let modes = *TTY_MODES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(modes) = modes {
        // SAFETY: `tty` is the chat's tty and `modes.cooked` came from tcgetattr on it.
        unsafe { libc::tcsetattr(tty, libc::TCSANOW, &modes.cooked) };
    }
    drain_output();
    // Stop with SIGTSTP's default action, as the shell expects, then restore on SIGCONT.
    disarm_suspend();
    if unsafe { libc::raise(libc::SIGTSTP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    arm_suspend()?;
    if let Some(modes) = modes {
        // SAFETY: as above; `modes.raw` is the mode the chat runs with.
        unsafe { libc::tcsetattr(tty, libc::TCSANOW, &modes.raw) };
    }
    if !MAIN_SCREEN.load(Ordering::SeqCst) {
        let _ = execute_once(ratatui::crossterm::terminal::EnterAlternateScreen);
    }
    let _ = execute_once(EnableBracketedPaste);
    let _ = execute_once(EnableFocusChange);
    if keyboard {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
        if execute_once(PushKeyboardEnhancementFlags(flags)).is_ok() {
            KEYBOARD_PUSHED.store(true, Ordering::SeqCst);
        }
        set_kitty_protocol_active(kitty);
    }
    let _ = execute_once(EnableMouseCapture);
    if MASTER.load(Ordering::SeqCst) >= 0 {
        start_pump()?;
    }
    CARET_ROW.store(-1, Ordering::SeqCst);
    SUSPENDED.store(false, Ordering::SeqCst);
    Ok(())
}

fn pump_wake() -> io::Result<&'static WakePipe> {
    if let Some(wake) = PUMP_WAKE.get() {
        return Ok(wake);
    }
    match PUMP_WAKE.set(WakePipe::new()?) {
        Ok(()) => Ok(PUMP_WAKE.get().expect("set just succeeded")),
        Err(_) => Ok(PUMP_WAKE
            .get()
            .expect("another thread stored the wake pipe")),
    }
}

fn start_pump() -> io::Result<()> {
    PUMP_STOP.store(false, Ordering::SeqCst);
    let wake = pump_wake()?;
    if PUMP_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(());
    }
    let real = REAL_STDIN.load(Ordering::SeqCst);
    let master = MASTER.load(Ordering::SeqCst);
    thread::spawn(move || {
        // SAFETY: `master` stays open until `leave_terminal`, which runs after this thread is done.
        let master = ManuallyDrop::new(unsafe { File::from_raw_fd(master) });
        pump_thread(real, wake, &master);
    });
    Ok(())
}

/// The real terminal as a child's stdin, since stdin itself is the pty the pump feeds.
pub fn child_stdin() -> Stdio {
    let real = REAL_STDIN.load(Ordering::SeqCst);
    if real < 0 {
        return Stdio::inherit();
    }
    // SAFETY: `real` is open; dup returns a new descriptor that `from_raw_fd` owns.
    match check(unsafe { libc::dup(real) }) {
        Ok(fd) => Stdio::from(unsafe { OwnedFd::from_raw_fd(fd) }),
        Err(_) => Stdio::inherit(),
    }
}

fn raw_pty(tty: libc::c_int) -> io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr, which fills it.
    let mut termios: libc::termios = unsafe { mem::zeroed() };
    check(unsafe { libc::tcgetattr(tty, &mut termios) })?;
    // SAFETY: cfmakeraw only edits the termios it is given.
    unsafe { libc::cfmakeraw(&mut termios) };
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: both out-pointers are valid; the name and window size are optional.
    check(unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::addr_of_mut!(termios),
            ptr::null_mut(),
        )
    })?;
    // SAFETY: openpty succeeded, so both descriptors are new and owned by nothing else.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // The master must not survive exec into a daemon or a tool child.
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: `fd` is open and owned by `master` or `slave`.
        check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok((master, slave))
}

/// Clears the paste state at leave: `stop_pump` has waited for the pump to leave, and a paste the process
/// left open must not keep TSP off in the next session of the same process. A suspend keeps it (see `PUMP_PASTE`).
fn reset_paste() {
    *PUMP_PASTE.lock().unwrap_or_else(PoisonError::into_inner) = PasteState::default();
}

/// Runs `pump` until a stop, then hands the pump back to a start that came in meanwhile. A fatal exit
/// ends the thread without reclaiming, so it cannot spin. The queue goes back to `PUMP_QUEUE` before the flag
/// is released, so the next pump takes it up.
fn pump_thread(real: libc::c_int, wake: &WakePipe, master: &File) {
    loop {
        let mut queue = mem::take(&mut *PUMP_QUEUE.lock().unwrap_or_else(PoisonError::into_inner));
        let mut paste = mem::take(&mut *PUMP_PASTE.lock().unwrap_or_else(PoisonError::into_inner));
        let ok = pump(real, wake, master, &mut queue, &mut paste);
        *PUMP_PASTE.lock().unwrap_or_else(PoisonError::into_inner) = paste;
        *PUMP_QUEUE.lock().unwrap_or_else(PoisonError::into_inner) = queue;
        PUMP_ACTIVE.store(false, Ordering::SeqCst);
        if !ok {
            return;
        }
        // A start clears STOP before it tries the flag, so a start that lost the race to this exit is
        // picked up here; a start that won spawns its own thread and this CAS fails.
        if PUMP_STOP.load(Ordering::SeqCst)
            || PUMP_ACTIVE
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
    }
}

/// Takes back the bytes a key reader flagged as stranded (see `STRANDED`), writes them and wakes the reader.
/// Returns false when the master is gone.
fn service_stranded(master: &File, queue: &mut Vec<u8>) -> bool {
    if !STRANDED.swap(false, Ordering::SeqCst) {
        return true;
    }
    take_stranded(queue);
    if !flush(master, queue) {
        return false;
    }
    if let Some(reader) = READER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        reader.wake.wake();
    }
    true
}

/// Pumps until a stop (returns true) or a fatal error (returns false). `queue` holds the translated bytes
/// not yet in the pty master, in order; the caller keeps them for the next pump.
fn pump(
    real: libc::c_int,
    wake: &WakePipe,
    master: &File,
    queue: &mut Vec<u8>,
    paste: &mut PasteState,
) -> bool {
    let mut pending = Vec::new();
    let mut buf = [0u8; 1024];
    // A stranded key is older than the carried-over queue, so it goes in front of that queue before the first flush.
    if !service_stranded(master, queue) {
        return false;
    }
    // A queue carried over from a stop goes out now, not when the real tty next has input.
    if !flush(master, queue) {
        return false;
    }
    while !PUMP_STOP.load(Ordering::SeqCst) {
        if !service_stranded(master, queue) {
            return false;
        }
        if pending.is_empty() {
            // Idle: block until the tty has input or `stop_pump` wakes the pump, then re-check the stop.
            if wait_input(real, wake, None, None, -1) == 0 {
                continue;
            }
        } else if !ready(real, HELD_PREFIX_MS) {
            // A held ESC prefix has its 20 ms deadline: no more bytes in time, so it goes out as it is. A held TSP
            // frame head gets the same deadline and is dropped, never forwarded as keys and never holding the input.
            if tsp::scan(&pending) == Scan::Partial {
                pending.clear();
            } else {
                paste.flushed(&pending);
                queue.append(&mut pending);
            }
            if !flush(master, queue) {
                return false;
            }
            continue;
        }
        // SAFETY: `buf` is valid for `buf.len()` bytes. `real` was reported readable, so read returns at once.
        let n = unsafe { libc::read(real, buf.as_mut_ptr().cast(), buf.len()) };
        let Ok(n) = usize::try_from(n) else {
            // EIO is the tty hanging up, the one read error that ends the pump. EINTR retries at once; any
            // other error backs off and retries, as the reader's poll does, so the stop flag is still checked.
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EIO) {
                return false;
            }
            if err.kind() != io::ErrorKind::Interrupted {
                thread::sleep(POLL_ERROR_BACKOFF);
            }
            continue;
        };
        if n == 0 {
            return false;
        }
        pending.extend_from_slice(&buf[..n]);
        let out = translate(&mut pending, paste);
        queue.extend_from_slice(&out);
        if !flush(master, queue) {
            return false;
        }
    }
    // A stop keeps the held prefix behind the queued bytes, for the next pump to write first. A held TSP frame
    // head is dropped, as on its deadline.
    if tsp::scan(&pending) == Scan::Partial {
        pending.clear();
    } else {
        paste.flushed(&pending);
        queue.append(&mut pending);
    }
    true
}

/// Writes `queue` into the pty master and returns false when the master is gone. The master never blocks:
/// a full master means fd 0 holds bytes crossterm has not read, and crossterm reads them only on a fresh edge,
/// which the pty raises when bytes arrive. Crossterm can miss that edge: a SIGWINCH it handles first in one
/// kevent batch returns before the tty is visited, and the edge is spent. So after `PTY_RETRY_MS` without room,
/// the bytes fd 0 holds are taken back into `queue` (`take_stranded`) and written again before the rest: that
/// write raises the edge crossterm needs. Stops early on `stop_pump`, with `queue` left as it is.
fn flush(master: &File, queue: &mut Vec<u8>) -> bool {
    while !queue.is_empty() && !PUMP_STOP.load(Ordering::SeqCst) {
        // SAFETY: `queue` is valid for `queue.len()` bytes and the master is open and non-blocking.
        let n = unsafe { libc::write(master.as_raw_fd(), queue.as_ptr().cast(), queue.len()) };
        if let Ok(n) = usize::try_from(n) {
            queue.drain(..n);
            continue;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                if !poll_fd(master.as_raw_fd(), libc::POLLOUT, PTY_RETRY_MS) {
                    take_stranded(queue);
                }
            }
            _ => return false,
        }
    }
    true
}

/// Moves the bytes fd 0 holds, which crossterm has not read, to the front of `queue`: they were written before
/// anything in `queue`. Called only when the splice exists, so fd 0 is the pty the pump feeds.
fn take_stranded(queue: &mut Vec<u8>) {
    let mut stranded = Vec::new();
    let mut buf = [0u8; 1024];
    // Crossterm's reader can drain fd 0 between the poll and the read below. On the blocking slave that read then
    // waits for a byte only the pump writes, so it never returns. The reads run non-blocking instead; crossterm
    // already treats WouldBlock on its own tty read as no input.
    // SAFETY: F_GETFL and F_SETFL on the open fd 0 touch only its file status flags.
    let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) };
    let restore = flags >= 0
        && unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0;
    while stranded.len() < STRANDED_MAX_BYTES && ready(libc::STDIN_FILENO, 0) {
        // SAFETY: `buf` is valid for its length; fd 0 is the open pty slave.
        let Ok(n) = usize::try_from(unsafe {
            libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len())
        }) else {
            break;
        };
        if n == 0 {
            break;
        }
        stranded.extend_from_slice(&buf[..n]);
    }
    if restore {
        // SAFETY: restores the status flags F_GETFL returned above.
        unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, flags) };
    }
    queue.splice(0..0, stranded);
}

fn wait_until(done: impl Fn() -> bool, millis: libc::c_int) -> bool {
    let mut left = i64::from(millis);
    while !done() {
        if left <= 0 {
            return done();
        }
        let step = left.min(10);
        thread::sleep(std::time::Duration::from_millis(step as u64));
        left -= step;
    }
    true
}

/// Where the input stream stands in a bracketed paste, carried from one read to the next. `end` counts the
/// bytes of `ESC[201~` the paste's last bytes match; `start` counts the bytes of `ESC[200~` already sent on
/// by a deadline, which the next read completes.
#[derive(Default)]
struct PasteState {
    open: bool,
    end: usize,
    start: usize,
}

impl PasteState {
    /// Notes a held prefix the pump sends on without translating it, so that a paste start it begins is still
    /// recognised when its remaining bytes arrive.
    fn flushed(&mut self, held: &[u8]) {
        if !self.open && !held.is_empty() && PASTE_START.starts_with(held) {
            self.start = held.len();
        }
    }
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Translates the input the pump holds. The bytes of a bracketed paste are text, so they pass through as they
/// are: a TSP head inside a paste is not a frame, and a paste cut short by a TSP head cannot lose its keys.
fn translate(input: &mut Vec<u8>, paste: &mut PasteState) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if paste.start > 0 {
            if input[i] == PASTE_START[paste.start] {
                out.push(input[i]);
                i += 1;
                paste.start += 1;
                if paste.start == PASTE_START.len() {
                    *paste = PasteState {
                        open: true,
                        ..PasteState::default()
                    };
                }
                continue;
            }
            paste.start = 0;
        }
        if paste.open {
            let byte = input[i];
            out.push(byte);
            i += 1;
            paste.end = if byte == PASTE_END[paste.end] {
                paste.end + 1
            } else if byte == PASTE_END[0] {
                1
            } else {
                0
            };
            if paste.end == PASTE_END.len() {
                *paste = PasteState::default();
            }
            continue;
        }
        if input[i..].starts_with(PASTE_START) {
            out.extend_from_slice(PASTE_START);
            i += PASTE_START.len();
            paste.open = true;
            continue;
        }
        if PASTE_START.starts_with(&input[i..]) {
            break;
        }
        match tsp::scan(&input[i..]) {
            Scan::Complete(len) => {
                let frame = input[i..i + len].to_vec();
                if let Some(tag) = tsp_flow::observe(&frame) {
                    out.extend_from_slice(&tsp_flow::marker_bytes(tag));
                }
                tsp::push_inbound(frame);
                i += len;
                continue;
            }
            Scan::Partial | Scan::Prefix => break,
            Scan::Other => {}
        }
        match parse_modified(&input[i..]) {
            Parsed::Complete {
                len,
                modifier,
                code,
            } => {
                out.extend_from_slice(b"\x1b[");
                out.extend_from_slice(code);
                out.push(b';');
                out.extend_from_slice(modifier);
                out.push(b'u');
                i += len;
            }
            Parsed::Partial => break,
            Parsed::Other => {
                out.push(input[i]);
                i += 1;
            }
        }
    }
    input.drain(..i);
    out
}

enum Parsed<'a> {
    Complete {
        len: usize,
        modifier: &'a [u8],
        code: &'a [u8],
    },
    Partial,
    Other,
}

/// Recognises `CSI 27 ; modifier ; code ~`, the form tmux sends for keys it cannot send as CSI u.
fn parse_modified(s: &[u8]) -> Parsed<'_> {
    const HEAD: &[u8] = b"\x1b[27;";
    let shared = s.len().min(HEAD.len());
    if s[..shared] != HEAD[..shared] {
        return Parsed::Other;
    }
    if s.len() < HEAD.len() {
        return Parsed::Partial;
    }
    let modifier_end = digits_end(s, HEAD.len());
    if modifier_end == s.len() {
        return Parsed::Partial;
    }
    if s[modifier_end] != b';' || modifier_end == HEAD.len() {
        return Parsed::Other;
    }
    let code_start = modifier_end + 1;
    let code_end = digits_end(s, code_start);
    if code_end == s.len() {
        return Parsed::Partial;
    }
    if s[code_end] != b'~' || code_end == code_start {
        return Parsed::Other;
    }
    Parsed::Complete {
        len: code_end + 1,
        modifier: &s[HEAD.len()..modifier_end],
        code: &s[code_start..code_end],
    }
}

fn digits_end(s: &[u8], from: usize) -> usize {
    s[from..]
        .iter()
        .position(|b| !b.is_ascii_digit())
        .map_or(s.len(), |n| from + n)
}

fn ready(fd: libc::c_int, millis: libc::c_int) -> bool {
    poll_fd(fd, libc::POLLIN, millis)
}

/// Whether `fd` reports `events` within `millis`.
fn poll_fd(fd: libc::c_int, events: libc::c_short, millis: libc::c_int) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid pollfd and the count is 1.
    unsafe { libc::poll(&mut pfd, 1, millis) > 0 }
}

/// Blocks until `fd` has input or hangs up, `wake` is written, `resize` (when given) gets a SIGWINCH, or
/// `timeout_ms` passes (-1 waits for ever). `fd` and the resize pipe may be -1, which poll ignores. Returns `fd`'s
/// `revents`, which is 0 when the wake, the resize, the timeout or a signal ended the wait. The wake pipe and the
/// resize pipe are drained here. A poll error other than EINTR is transient: it backs off and returns 0, so the
/// caller polls again instead of losing input.
fn wait_input(
    fd: libc::c_int,
    wake: &WakePipe,
    resize: Option<&WakePipe>,
    suspend: Option<&WakePipe>,
    timeout_ms: libc::c_int,
) -> libc::c_short {
    let mut pfds = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake.read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: resize.map_or(-1, |pipe| pipe.read.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: suspend.map_or(-1, |pipe| pipe.read.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: `pfds` holds four valid pollfds and the count is 4.
    if unsafe { libc::poll(pfds.as_mut_ptr(), 4, timeout_ms) } < 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            thread::sleep(POLL_ERROR_BACKOFF);
        }
        return 0;
    }
    if pfds[1].revents != 0 {
        wake.drain();
    }
    if let Some(pipe) = resize.filter(|_| pfds[2].revents != 0) {
        pipe.drain();
    }
    if let Some(pipe) = suspend.filter(|_| pfds[3].revents != 0) {
        pipe.drain();
        SUSPEND_SIGNALED.store(true, Ordering::SeqCst);
    }
    pfds[0].revents
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

