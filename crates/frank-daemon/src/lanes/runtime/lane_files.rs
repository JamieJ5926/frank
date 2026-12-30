//! The one ordered writer for the small lane files a wire op or a lane step writes. The serving
//! thread queues a job here and awaits its ack, so a slow disk holds up that one answer and no other.

use std::future::Future;
use std::sync::OnceLock;

use frank_fs::ordered_writer::{Ack, OrderedWriter};

/// `None` when the writer thread could not start. Each caller then sees a writer whose thread is
/// gone, and reports the work it lost.
fn writer() -> Option<&'static OrderedWriter> {
    static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            OrderedWriter::start("frank-lane-files-writer")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the lane files writer thread: {error}");
                })
                .ok()
        })
        .as_ref()
}

/// Queues `job`. `Err` when the writer thread is gone (the job is dropped).
pub fn submit(job: impl FnOnce() + Send + 'static) -> Result<(), ()> {
    writer().ok_or(())?.submit(job)
}

/// Queues `job` and returns its [`Ack`]. A writer that never started acks `None` at once.
pub fn submit_acked<R: Send + 'static>(job: impl FnOnce() -> R + Send + 'static) -> Ack<R> {
    match writer() {
        Some(writer) => writer.submit_acked(job),
        None => Ack::gone(),
    }
}

/// Completes once every job queued before this call has finished.
pub fn written() -> impl Future<Output = ()> + 'static {
    let ack = submit_acked(|| ());
    async move {
        let _ = ack.await;
    }
}

/// Blocks until every job queued before this call has run. Call before a process exit or a reload
/// exec that runs no destructors.
pub fn flush() {
    if let Some(writer) = writer() {
        writer.flush();
    }
}
