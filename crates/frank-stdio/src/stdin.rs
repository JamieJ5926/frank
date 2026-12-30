use std::io;
use std::thread;

use frank_rpc::jsonl::JsonlLines;
use tokio::sync::mpsc;

/// Reads stdin on a thread of its own, because a read blocks. Each line goes to the loop; the read
/// error that ends stdin goes there too, so it fails the mode instead of looking like end of input.
/// `tx` is bounded: the thread waits while the loop is `stdin_queue_depth` records behind. A record
/// over `max_record_bytes` ends stdin with an error naming `key`.
pub(crate) fn spawn_reader(
    tx: mpsc::Sender<io::Result<String>>,
    max_record_bytes: usize,
    key: &'static str,
) {
    thread::spawn(move || {
        let mut lines = JsonlLines::new(io::stdin().lock(), max_record_bytes, key);
        loop {
            let record = lines.next_line().transpose();
            let Some(record) = record else { break };
            let failed = record.is_err();
            if tx.blocking_send(record).is_err() || failed {
                break;
            }
        }
    });
}
