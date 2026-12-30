//! One ordered background writer: a named thread that runs submitted jobs in submission order.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// A named background thread that runs submitted jobs one at a time, in submission order.
///
/// Every job submitted before a given `submit` call has run before that job starts, and no two
/// jobs run at once, so when all writes to one file go through one `OrderedWriter` the file's
/// writes land in the order they were submitted. Ordering is per submitter after that submitter's
/// own submit returns: a job is in the queue when `submit` returns, so anything queued later by
/// the same thread runs after it. Jobs queued by two threads with no synchronization between
/// them have no guaranteed relative order beyond what the channel gives.
///
/// A job's success is not known when `submit` returns. A caller that needs the result, or needs
/// to know a write failed, uses [`OrderedWriter::submit_acked`] and awaits its [`Ack`], or has the
/// job log its own error inside the job. A panicking job is reported on stderr and the writer keeps
/// running.
#[derive(Clone)]
pub struct OrderedWriter {
    tx: Sender<Job>,
    name: &'static str,
}

impl OrderedWriter {
    /// Spawns a thread named `name` that runs submitted jobs one at a time, in submission order.
    pub fn start(name: &'static str) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || writer_loop(rx, name))?;
        Ok(Self { tx, name })
    }

    /// The name the writer thread was started with.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Queues `job`. Err(()) when the writer thread is gone (the job is dropped).
    pub fn submit(&self, job: impl FnOnce() + Send + 'static) -> Result<(), ()> {
        self.tx.send(Box::new(job)).map_err(|_| ())
    }

    /// Queues `job` and blocks until it has run; None when the writer thread is gone or the job
    /// panicked.
    pub fn submit_and_wait<R: Send + 'static>(
        &self,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Option<R> {
        let (reply, done) = mpsc::channel();
        let queued = self
            .tx
            .send(Box::new(move || {
                let result = job();
                let _ = reply.send(result);
            }))
            .is_ok();
        if !queued {
            return None;
        }
        done.recv().ok()
    }

    /// Queues `job` without waiting and returns an [`Ack`] of its result. Awaiting the ack is the
    /// only wait; dropping it leaves the job to run.
    pub fn submit_acked<R: Send + 'static>(
        &self,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Ack<R> {
        let slot = Arc::new(Mutex::new(Slot {
            done: None,
            waker: None,
        }));
        // The completer travels with the job, so a job the channel drops unrun still completes the ack.
        let completer = Completer {
            slot: Arc::clone(&slot),
            result: None,
        };
        let _ = self.tx.send(Box::new(move || {
            let mut completer = completer;
            completer.result = Some(job());
        }));
        Ack { slot }
    }

    /// Blocks until every job submitted before this call has run. Returns when the thread is gone.
    pub fn flush(&self) {
        let (done, wait) = mpsc::channel();
        if self
            .tx
            .send(Box::new(move || {
                let _ = done.send(());
            }))
            .is_ok()
        {
            let _ = wait.recv();
        }
    }
}

/// The result of a job queued with [`OrderedWriter::submit_acked`]. It resolves to the job's return
/// value once the job has run, or to `None` when the writer thread is gone or the job panicked.
pub struct Ack<R> {
    slot: Arc<Mutex<Slot<R>>>,
}

impl<R> Ack<R> {
    /// An ack that resolves to `None` at once, for a writer that never started.
    pub fn gone() -> Self {
        Self {
            slot: Arc::new(Mutex::new(Slot {
                done: Some(None),
                waker: None,
            })),
        }
    }
}

struct Slot<R> {
    /// Set once, when the job finishes or is dropped: the result, or `None` for a lost job.
    done: Option<Option<R>>,
    waker: Option<Waker>,
}

/// Sets its ack's result when dropped. A job that returns stores its value first; a job that panics,
/// or is dropped unrun, leaves `None`.
struct Completer<R> {
    slot: Arc<Mutex<Slot<R>>>,
    result: Option<R>,
}

impl<R> Drop for Completer<R> {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        slot.done = Some(self.result.take());
        if let Some(waker) = slot.waker.take() {
            waker.wake();
        }
    }
}

impl<R> Future for Ack<R> {
    type Output = Option<R>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<R>> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.done.take() {
            Some(done) => Poll::Ready(done),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

fn writer_loop(rx: Receiver<Job>, name: &'static str) {
    while let Ok(job) = rx.recv() {
        if std::panic::catch_unwind(AssertUnwindSafe(job)).is_err() {
            eprintln!("frank: {name} writer: job panicked");
        }
    }
}
