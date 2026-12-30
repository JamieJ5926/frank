use super::*;

/// One entry that landed in a session file, for the sessions writer below: the file's path, the
/// byte just past its line, its index in the file, and the entry. Boxed as the large payload.
pub struct AppendedEntry {
    pub path: PathBuf,
    pub end_offset: u64,
    pub first_seq: usize,
    pub entry: Box<frank_session::session::entries::SessionEntry>,
}

/// What the sessions writer thread takes off its channel, in the order it was sent.
enum Work {
    Entry(AppendedEntry),
    /// Answered once everything queued before it is written.
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// The way to hand one sessions writer thread its entries.
#[derive(Clone)]
pub struct SessionsSender(Sender<Work>);

impl SessionsSender {
    /// Queues `entry`; false when the writer has gone.
    pub fn send(&self, entry: AppendedEntry) -> bool {
        self.0.send(Work::Entry(entry)).is_ok()
    }
}

/// The sessions writer's registry: one thread per archive path, as `WRITERS` is for the index, with
/// the busy timeout that bounds its writes and the wait for them.
static SESSION_WRITERS: OnceLock<Mutex<Vec<(PathBuf, SessionsSender, u64)>>> = OnceLock::new();

/// The sender of the sessions writer thread owning the connection to the archive at `path`; it
/// writes entries in arrival order. The archive is `sessions.sqlite`, a different database from
/// the metrics index `writer` above opens (`session_archive::open` runs its DDL, and
/// `write_rows` assumes a metrics connection), so this is its own thread keyed by the archive
/// path, beside the index writer, never through it. A thread that cannot start degrades to
/// dropping the entry, which the archive pass backfills.
pub fn sessions_writer(path: &Path, busy_timeout_ms: u64, roles: Vec<String>) -> SessionsSender {
    let mut writers = SESSION_WRITERS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some((_, sender, _)) = writers.iter().find(|(known, _, _)| known == path) {
        return sender.clone();
    }
    let (sender, receiver) = mpsc::channel();
    let sender = SessionsSender(sender);
    let owned = path.to_path_buf();
    if thread::Builder::new()
        .name("frank-sessions-writer".to_owned())
        .spawn(move || run_sessions_writer(&owned, receiver, busy_timeout_ms, roles))
        .is_ok()
    {
        writers.push((path.to_path_buf(), sender.clone(), busy_timeout_ms));
    }
    sender
}

/// Returns once every entry already queued to a sessions writer is written, or once that writer's
/// `sessionSearch.archiveBusyTimeoutMs` has passed. A process that started no writer returns at once.
/// Dropping the future ends the wait. The archive pass fills what is left either way.
pub async fn flush_sessions_writers() {
    let Some(writers) = SESSION_WRITERS.get() else {
        return;
    };
    let waits: Vec<_> = writers
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(_, sender, busy_timeout_ms)| {
            let (done, written) = tokio::sync::oneshot::channel();
            // A writer that has gone drops `done`, so its wait ends at once.
            let _ = sender.0.send(Work::Flush(done));
            // Clamped as `session_archive::open` clamps the same setting.
            let limit = std::time::Duration::from_millis((*busy_timeout_ms).min(i32::MAX as u64));
            (written, tokio::time::Instant::now() + limit)
        })
        .collect();
    for (written, deadline) in waits {
        let _ = tokio::time::timeout_at(deadline, written).await;
    }
}

/// The sessions writer's loop: one connection to the archive, opened on the first entry and kept.
/// A failed write drops its connection and the entry: the session file holds the bytes, the
/// checkpoint was never advanced, so the archive pass re-derives the entry. A panicked write is
/// logged and the loop goes on; errors never reach the turn that appended.
fn run_sessions_writer(
    path: &Path,
    receiver: Receiver<Work>,
    busy_timeout_ms: u64,
    roles: Vec<String>,
) {
    let mut conn: Option<Connection> = None;
    while let Ok(work) = receiver.recv() {
        let entry = match work {
            Work::Entry(entry) => entry,
            Work::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        };
        // The connection is taken out and put back, as `write_job` does: a panic that unwound
        // through the connection would drop it by name, so the panic is caught here and the
        // connection dropped below instead.
        let held = conn.take();
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            let conn = match held {
                Some(conn) => conn,
                None => crate::session_archive::open_derived(path, busy_timeout_ms)?,
            };
            let result = crate::session_archive::insert_appended_entry(
                &conn,
                &entry.path,
                entry.end_offset,
                entry.first_seq,
                &roles,
                &entry.entry,
            );
            Ok::<(Connection, anyhow::Result<()>), anyhow::Error>((conn, result))
        }));
        match result {
            Ok(Ok((opened, Ok(())))) => {
                conn = Some(opened);
            }
            Ok(Ok((_, Err(error)))) | Ok(Err(error)) => {
                eprintln!(
                    "frank: sessions writer: could not archive {}: {error:#}",
                    entry.path.display()
                );
            }
            Err(_) => {
                eprintln!(
                    "frank: sessions writer: a write panicked for {}: the write panicked; the writer goes on with the next entry",
                    entry.path.display()
                );
            }
        }
    }
}

