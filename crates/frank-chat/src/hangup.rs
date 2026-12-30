//! What the chat does when its terminal goes away: the watchdog that notices the tty hung up, the
//! bound its shutdown gets, and the exit that skips the final draw.
//!
//! Source: old Frank `crates/frank_chat/src/hangup_shutdown.rs` and
//! `crates/frank_chat/src/input_hangup.rs` (earlier Frank b134a9536), the poll for a hung-up fd,
//! the watchdog threads and the bounded shutdown. Frank: the deadline is `chat.hangupSecs` instead
//! of a constant, the terminal restore is frank-tui's `leave_terminal`, and the record close the
//! donor guarded is gone, so the work the bound wraps is `Chat::close`.

use std::future::Future;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::time::Duration;

use frank_settings;

use frank_tui::terminal::leave_terminal;

use frank_headless::signals::Shutdown;

/// The signals that mean a descriptor is gone. The watchdog requests `POLLIN` with them because
/// Darwin reports `POLLHUP` on a pty only when an event was asked for.
const HANGUP: libc::c_short = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

/// How long the watchdog waits before it looks at unread input again. Only unread input with no hangup
/// takes that wait; an idle tty never does.
const UNREAD_BACKOFF_MS: libc::c_int = 50;

/// `chat.hangupSecs` as the running chat resolved it, or [`UNSET`] before any chat loaded settings.
static HANGUP_SECS: AtomicU64 = AtomicU64::new(UNSET);

const UNSET: u64 = u64::MAX;

/// The exit code a SIGHUP run ends with, 128 plus the signal number.
const SIGHUP_EXIT: i32 = 129;

/// Records the bound the chat resolved, so a hangup that reaches the process as a signal waits no
/// longer than one that reaches it as a closed terminal.
pub(crate) fn set_secs(secs: u64) {
    HANGUP_SECS.store(secs, Ordering::Relaxed);
}

/// Whether the chat owns the terminal right now. The bound covers a chat's shutdown only: print,
/// json and rpc mode hold no tty, and their stdout is a response a restore would scribble on.
static CHAT_RUNNING: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_running(running: bool) {
    CHAT_RUNNING.store(running, Ordering::Relaxed);
}

/// Arms the exit watchdog for a SIGHUP with the chat's bound: a shutdown that stalls on a tty that
/// is already gone would otherwise keep the process alive.
pub fn arm_for_signal(shutdown: Shutdown) {
    if !CHAT_RUNNING.load(Ordering::Relaxed) {
        return;
    }
    // The sender is deliberately kept: dropping it disarms the watchdog, and this bound has to
    // outlive the call so that a shutdown which never returns still ends inside it.
    std::mem::forget(arm_exit_watchdog(bound(), SIGHUP_EXIT, Some(shutdown)));
}

/// The chat's bound, or the registry's default for `chat.hangupSecs` before any chat has run.
fn bound() -> Duration {
    let secs = match HANGUP_SECS.load(Ordering::Relaxed) {
        UNSET => frank_settings::lookup("chat.hangupSecs")
            .and_then(|row| row.default.parse().ok())
            .unwrap_or(0),
        secs => secs,
    };
    deadline(secs)
}

/// The bound a dead tty's shutdown gets: `chat.hangupSecs`.
pub(crate) fn deadline(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

/// Runs `work`, giving up at `deadline`. `None` means the deadline won and the future was dropped.
pub(crate) async fn bounded<T>(work: impl Future<Output = T>, deadline: Duration) -> Option<T> {
    tokio::time::timeout(deadline, work).await.ok()
}

/// Watches `fd` and fires once when the terminal hangs up. `None` when `fd` is not a tty, or the
/// watchdog thread could not start.
pub(crate) fn watch(fd: libc::c_int) -> Option<Hangup> {
    // SAFETY: isatty only inspects the validity and type of the descriptor.
    if unsafe { libc::isatty(fd) } == 0 {
        return None;
    }
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: pipe returned two new descriptors that nothing else owns.
    let (wake_rx, wake) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for d in fds {
        // SAFETY: `d` is a descriptor this function owns.
        unsafe { libc::fcntl(d, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("chat-hangup-watchdog".into())
        .spawn(move || {
            // POLLIN must be requested: Darwin reports POLLHUP on a pty only with an event asked for
            // (measured: events 0 on a closed master returns nothing, POLLIN returns 0x11). Unread input
            // wakes this thread until the key reader or the pump reads it, which is brief while they run.
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_rx.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                // SAFETY: `pfds` holds two valid, initialized pollfds for the length of the call.
                if unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) } < 0 {
                    let errno = std::io::Error::last_os_error().raw_os_error();
                    if errno == Some(libc::EINTR) {
                        continue;
                    }
                    // EAGAIN and ENOMEM are transient (macOS poll(2) lists EAGAIN as "Allocation of internal
                    // data structures fails. A subsequent request may succeed."), so they retry; any other
                    // failure is reported as a hangup as before.
                    if errno == Some(libc::EAGAIN) || errno == Some(libc::ENOMEM) {
                        std::thread::sleep(Duration::from_millis(UNREAD_BACKOFF_MS as u64));
                        continue;
                    }
                    let _ = tx.send(());
                    return;
                }
                // The Hangup was dropped: its write end is closed and the pipe reports POLLHUP.
                if pfds[1].revents != 0 {
                    return;
                }
                let revents = pfds[0].revents;
                if revents & HANGUP != 0 {
                    // POLLNVAL means the descriptor is closed, not that the terminal hung up; only
                    // a real hangup redirects stdio.
                    if revents & libc::POLLHUP != 0 {
                        silence_stdio();
                    }
                    let _ = tx.send(());
                    return;
                }
                // Unread input with no hangup: POLLIN stays ready until a reader takes the bytes, and
                // none runs while the reader or pump is stopped (suspend, the bounded close). Back off on
                // the wake pipe alone, so dropping the Hangup still ends the wait at once.
                if revents & libc::POLLIN != 0 {
                    let mut wake_only = [libc::pollfd {
                        fd: wake_rx.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    }];
                    // SAFETY: `wake_only` holds one valid, initialized pollfd for the length of the call.
                    unsafe { libc::poll(wake_only.as_mut_ptr(), 1, UNREAD_BACKOFF_MS) };
                    if wake_only[0].revents != 0 {
                        return;
                    }
                }
            }
        });
    thread.ok().map(|_| Hangup { rx, _wake: wake })
}

/// Arms the thread that ends the process if shutdown runs past `deadline`. Send `()` on the sender
/// to disarm it. `ended` is the shutdown the run would have printed on its way out, so a shutdown
/// that never returns still says why the process left; `None` for a shutdown that was not a signal.
pub(crate) fn arm_exit_watchdog(
    deadline: Duration,
    exit_code: i32,
    ended: Option<Shutdown>,
) -> Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let _ = std::thread::Builder::new()
        .name("chat-hangup-exit".into())
        .spawn(move || match rx.recv_timeout(deadline) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
            Err(RecvTimeoutError::Timeout) => {
                // `process::exit` runs no destructors, so the tracked job and MCP process groups
                // main would have killed on its way out are killed here first.
                frank_proc::process_groups::kill_all();
                leave_terminal();
                // Not `eprintln!`: it panics on a hung-up tty, and it blocks past the deadline on a
                // stalled one, or on the stderr lock another blocked writer holds.
                let log = match &ended {
                    Some(shutdown) => {
                        frank_tui::sink::write_exit_line(shutdown.notice().to_string());
                        shutdown.reason.as_str()
                    }
                    None => "signal SIGHUP",
                };
                // `process::exit` runs no destructor, so the log line has to be written here.
                frank_machine::process_log::note_exit("frank", log);
                frank_session::session::store::flush_transcript_writer();
                std::process::exit(exit_code);
            }
        });
    tx
}

/// Points fds 0, 1 and 2 at `/dev/null` once the tty is gone. ratatui's `Drop` and panic hook
/// `eprint` on the stdio that just hung up, and that write panics, so the exit path has to write
/// somewhere that still accepts it.
fn silence_stdio() {
    // SAFETY: `open` takes a valid NUL-terminated path; the fd it returns is owned here and closed below.
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if null < 0 {
        return;
    }
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: dup2 only replaces the descriptor numbered `fd` with a duplicate of `null`.
        unsafe { libc::dup2(null, fd) };
    }
    // SAFETY: `null` is the spare descriptor opened above and nothing else holds it.
    unsafe { libc::close(null) };
}

/// Whether `fd` reports a hangup right now. Read after the loop ends to tell a closed terminal from
/// a clean quit.
pub(crate) fn gone(fd: libc::c_int) -> bool {
    poll_revents(fd, 0) & HANGUP != 0
}

fn poll_revents(fd: libc::c_int, timeout_ms: libc::c_int) -> libc::c_short {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid, initialized pollfd for the length of the call.
    let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ready > 0 { pfd.revents } else { 0 }
}

/// An armed watchdog. `rx` fires when the terminal hangs up. Dropping it closes the pipe's write
/// end, which wakes the watchdog thread so it returns.
pub(crate) struct Hangup {
    rx: tokio::sync::oneshot::Receiver<()>,
    _wake: OwnedFd,
}

/// Resolves when the terminal hangs up, or never when no watchdog is armed.
pub(crate) async fn hung_up(hangup: &mut Option<Hangup>) {
    match hangup {
        Some(hangup) => {
            let _ = (&mut hangup.rx).await;
        }
        None => std::future::pending().await,
    }
}
