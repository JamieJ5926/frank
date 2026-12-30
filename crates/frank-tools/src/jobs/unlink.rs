//! Removes capture, exit and spill files on one thread of their own, so an unlink never stalls the
//! thread that runs turns. A path queued here must never be created again, or a late removal would
//! delete the newer file: these names carry random hex and are opened `create_new`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{SyncSender, sync_channel};

use super::tool::capture_name;

/// Removals the queue holds before `queue_unlink` waits for the thread.
const QUEUE_DEPTH: usize = 1024;

enum Message {
    Remove(PathBuf),
    /// Answered once every removal queued before it is done.
    Flush(SyncSender<()>),
}

/// The thread's queue, made by the first removal. `None` when the OS refused the thread.
static QUEUE: OnceLock<Option<SyncSender<Message>>> = OnceLock::new();

fn start() -> Option<SyncSender<Message>> {
    let (sender, receiver) = sync_channel(QUEUE_DEPTH);
    std::thread::Builder::new()
        .name("capture-unlink".to_owned())
        .spawn(move || {
            for message in receiver {
                match message {
                    Message::Remove(path) => unlink(&path),
                    // The flusher waits on the answer, so it is there to take it.
                    Message::Flush(done) => drop(done.send(())),
                }
            }
        })
        .ok()
        .map(|_| sender)
}

/// Queues `path` for removal. With no thread to take it, it is removed here.
pub(crate) fn queue_unlink(path: PathBuf) {
    let Some(sender) = QUEUE.get_or_init(start) else {
        return unlink(&path);
    };
    if let Err(error) = sender.send(Message::Remove(path))
        && let Message::Remove(path) = error.0
    {
        unlink(&path);
    }
}

/// Blocks until every removal queued so far is done.
pub(super) fn flush() {
    let Some(Some(sender)) = QUEUE.get() else {
        return;
    };
    let (done, waited) = sync_channel(1);
    if sender.send(Message::Flush(done)).is_ok() && waited.recv().is_err() {
        eprintln!("frank-coding: the capture removal thread stopped before its queue was empty");
    }
}

fn unlink(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != ErrorKind::NotFound
    {
        eprintln!(
            "frank-coding: removing capture file {}: {error}",
            capture_name(path)
        );
    }
}
