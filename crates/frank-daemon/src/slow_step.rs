//! Slow-step timing for the serve loop. Each arm of the loop in `lib.rs` runs inside an `Arm` guard,
//! and an arm that holds the loop past `daemon.slowStepMs` writes one daemon.log line naming it.
//! Tasks started with `spawn_named` time each of their polls. The idle tick reports how late it ran,
//! and names the arm or task that held the loop for most of that time. A stall sample shows only the
//! thread's stack, which for an awaited launch is idle, so these lines give the name.
//! Both lines carry `cpu_ms`, the daemon thread's CPU time: near `ms` it was computing, well
//! below it was blocked or waiting for a CPU. The lag line then has `held_ms`, how much of the late
//! time the named arm or task covered, and `op` when it was a connection serving a request.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::Daemon;

/// The lag of the newest idle tick, in milliseconds, as `loop_lag` measured it.
static LAST_LAG_MS: AtomicU64 = AtomicU64::new(0);
/// How many idle ticks `loop_lag` has measured. A pacer that waits for a fresh sample waits for this to move.
static LAG_SAMPLES: AtomicU64 = AtomicU64::new(0);

/// The newest idle tick's lag in milliseconds, and how many ticks have been measured so far.
pub(crate) fn lag_sample() -> (u64, u64) {
    (
        LAST_LAG_MS.load(Ordering::Acquire),
        LAG_SAMPLES.load(Ordering::Acquire),
    )
}

/// How many completed spans are kept, arms and task polls together. When newer spans may have pushed
/// out the longest one, the lag is named `unknown`.
const SPANS: usize = 64;

/// The wall time, and the CPU time this thread has used so far.
#[derive(Clone, Copy)]
struct Reading {
    at: Instant,
    cpu: Duration,
}

impl Reading {
    fn now() -> Reading {
        Reading {
            at: Instant::now(),
            cpu: thread_cpu(),
        }
    }
}

/// The CPU time the calling thread has used.
fn thread_cpu() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec that the call only writes to.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(rc, 0, "thread CPU clock");
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// One completed arm or task poll: its name, when it was entered, when it left, and the request it
/// served, or `""`.
type Span = (&'static str, Reading, Reading, &'static str);

thread_local! {
    /// The request of the task poll now running, or `""`, and whether that request has finished.
    static POLL_OP: Cell<(&'static str, bool)> = const { Cell::new(("", false)) };
}

/// Marks the running task as serving `op` until the guard drops, so its recorded polls carry the name.
/// A poll that serves several requests carries the last one.
pub(crate) fn serving(op: &'static str) -> Serving {
    POLL_OP.set((op, false));
    Serving
}

/// The mark `serving` set. Its drop ends it: the poll that finished the request still carries the
/// name, later polls do not.
pub(crate) struct Serving;

impl Drop for Serving {
    fn drop(&mut self) {
        let (op, _) = POLL_OP.get();
        POLL_OP.set((op, true));
    }
}

/// The last completed spans, as a ring, with the slot the next span goes in.
static SPAN_RING: Mutex<([Option<Span>; SPANS], usize)> = Mutex::new(([None; SPANS], 0));

/// The shortest task poll that is recorded, in nanoseconds. See `set_poll_floor`.
static POLL_FLOOR_NS: AtomicU64 = AtomicU64::new(u64::MAX);

thread_local! {
    /// The latest idle tick on this daemon thread, used when no kept span precedes the deadline.
    static LAST_TICK: Cell<Option<Reading>> = const { Cell::new(None) };
}

/// Sets the shortest recorded task poll to the lag threshold divided by the ring size. Shorter polls
/// are not recorded, so task polls alone cannot fill the ring in less time than a reportable lag.
/// Until serve calls this, no task poll is recorded. Serve calls it on the daemon thread just before
/// the loop, so it also takes the reading that stands for the first idle tick.
pub(crate) fn set_poll_floor(threshold: Duration) {
    LAST_TICK.set(Some(Reading::now()));
    let floor = threshold / SPANS as u32;
    POLL_FLOOR_NS.store(floor.as_nanos() as u64, Ordering::Relaxed);
}

/// Puts one completed span in the ring.
fn record(name: &'static str, entered: Reading, left: Reading, op: &'static str) {
    let mut ring = SPAN_RING.lock().expect("slow step span lock");
    let next = ring.1;
    ring.0[next] = Some((name, entered, left, op));
    ring.1 = (next + 1) % SPANS;
}

/// A task's future with its name, and the request it is serving between polls. Each poll past the
/// floor is recorded as a span.
struct Timed<F> {
    name: &'static str,
    op: &'static str,
    future: Pin<Box<F>>,
}

impl<F: Future> Future for Timed<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let entered = Reading::now();
        POLL_OP.set((self.op, false));
        let result = self.future.as_mut().poll(cx);
        let (op, finished) = POLL_OP.get();
        self.op = if finished { "" } else { op };
        let left = Instant::now();
        let floor = u128::from(POLL_FLOOR_NS.load(Ordering::Relaxed));
        if left.duration_since(entered.at).as_nanos() >= floor {
            let left = Reading {
                at: left,
                cpu: thread_cpu(),
            };
            record(self.name, entered, left, op);
        }
        result
    }
}

/// Spawns `future` on the current `LocalSet` as a task whose polls are timed under `name`.
#[track_caller]
pub(crate) fn spawn_named<F>(name: &'static str, future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    tokio::task::spawn_local(Timed {
        name,
        op: "",
        future: Box::pin(future),
    })
}

/// One loop arm's body, timed from `arm` to its drop.
pub(crate) struct Arm<'a> {
    name: &'static str,
    started: Reading,
    threshold: Duration,
    daemon: &'a Daemon,
}

/// Starts timing the body of the loop arm `name`. The body's block holds the guard.
pub(crate) fn arm<'a>(name: &'static str, threshold: Duration, daemon: &'a Daemon) -> Arm<'a> {
    Arm {
        name,
        started: Reading::now(),
        threshold,
        daemon,
    }
}

impl Drop for Arm<'_> {
    fn drop(&mut self) {
        let ended = Reading::now();
        record(self.name, self.started, ended, "");
        let took = ended.at.duration_since(self.started.at);
        if took > self.threshold {
            crate::log::line(&format!(
                "frank-daemon: slow step arm={} ms={} lanes={} cpu_ms={}",
                self.name,
                took.as_millis(),
                self.daemon.lanes().running_lane_count(),
                ended.cpu.saturating_sub(self.started.cpu).as_millis()
            ));
        }
    }
}

/// The thread's CPU time from `scheduled` to `now`. Nothing reads the clock at `scheduled` itself,
/// so the CPU time between the readings on either side of it is split. Inside a recorded span it is
/// split in proportion to the wall time on each side. Outside one the thread was idle or in short
/// polls, and the CPU time counts as late, up to the late wall time. Everything after that is exact.
fn lag_cpu(
    ring: &[Option<Span>; SPANS],
    last_tick: Option<Reading>,
    scheduled: Instant,
    now: Reading,
) -> Duration {
    let mut before = last_tick;
    let mut after = now;
    let mut in_span = false;
    for &(_, entered, left, _) in ring.iter().flatten() {
        in_span |= entered.at <= scheduled && scheduled < left.at;
        for reading in [entered, left] {
            if reading.at > scheduled {
                if reading.at < after.at {
                    after = reading;
                }
            } else if before.is_none_or(|kept| kept.at < reading.at) {
                before = Some(reading);
            }
        }
    }
    let late = after.at.saturating_duration_since(scheduled);
    let around = before.map_or(Duration::ZERO, |before| {
        after.cpu.saturating_sub(before.cpu)
    });
    let share = match before {
        Some(before) if in_span => {
            around.mul_f64(late.div_duration_f64(after.at.saturating_duration_since(before.at)))
        }
        _ => around.min(late),
    };
    (now.cpu.saturating_sub(after.cpu) + share).min(now.at.saturating_duration_since(scheduled))
}

/// The idle tick's lag: how far past its scheduled instant it ran. Over `threshold`, it names the
/// span, an arm or a task poll, with the longest overlap with the time from `scheduled` to now. An
/// arm that awaits encloses the task polls that ran during it, so the arm is named. `none` when no
/// span overlaps, as when the process was stopped outside any span. `unknown` when the ring is full
/// and an overwritten span could have overlapped for longer. `cpu_ms` is `lag_cpu`. `held_ms` is the
/// longest kept overlap, the named span's unless the name is `unknown`. `op` follows it when the named
/// span served a request. Every tick's reading is kept for the next one.
pub(crate) fn loop_lag(scheduled: Instant, threshold: Duration) {
    let now = Reading::now();
    let last_tick = LAST_TICK.replace(Some(now));
    let lag = now.at.saturating_duration_since(scheduled);
    LAST_LAG_MS.store(lag.as_millis() as u64, Ordering::Release);
    LAG_SAMPLES.fetch_add(1, Ordering::AcqRel);
    if lag > threshold {
        // The ring lock is released before the log write, as `Arm::drop` does: a log write that
        // falls back to stderr must not run with the lock held.
        let (last, cpu, held, op) = {
            let ring = SPAN_RING.lock().expect("slow step span lock");
            let mut longest = Duration::ZERO;
            let mut name = "none";
            let mut served = "";
            for &(span, entered, left, op) in ring.0.iter().flatten() {
                let overlap = left.at.saturating_duration_since(entered.at.max(scheduled));
                if overlap > longest {
                    longest = overlap;
                    name = span;
                    served = op;
                }
            }
            // The oldest kept span is in the slot the next one overwrites. Every overwritten span
            // ended before it did, so none overlapped for longer than the time from `scheduled` to
            // its end.
            let hidden = ring.0[ring.1].is_some_and(|(_, _, left, _)| {
                left.at.saturating_duration_since(scheduled) > longest
            });
            let last = if hidden { "unknown" } else { name };
            let op = if hidden { "" } else { served };
            (
                last,
                lag_cpu(&ring.0, last_tick, scheduled, now),
                longest,
                op,
            )
        };
        let (op_key, op) = if op.is_empty() {
            ("", "")
        } else {
            (" op=", op)
        };
        crate::log::line(&format!(
            "frank-daemon: loop lag ms={} last={last} cpu_ms={} held_ms={}{op_key}{op}",
            lag.as_millis(),
            cpu.as_millis(),
            held.as_millis()
        ));
    }
}
