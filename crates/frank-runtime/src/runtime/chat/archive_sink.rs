use super::*;
use std::sync::Arc;

/// The entry sink the archive installs. It hands each entry that landed in its plain file to the
/// sessions writer thread, which owns the archive connection and writes the row with the file's
/// checkpoint, so the next pass reads only past it. The sink never waits on the disk: the channel
/// is unbounded and the job is owned, so the send cannot block; a send that fails means the writer
/// has gone, and the archive pass backfills the entry from the file. The roles are the settings'
/// own, so a role the pass does not keep never reaches a row, and a checkpoint this sink writes
/// names the roles it wrote under.
pub(crate) fn archive_entry_sink(
    path: PathBuf,
    busy_timeout_ms: u64,
    roles: Vec<String>,
) -> frank_session::session::store::EntrySink {
    let sender = frank_archive::index::sessions_writer(&path, busy_timeout_ms, roles);
    Arc::new(move |file, end_offset, first_seq, entry| {
        let _ = sender.send(frank_archive::index::AppendedEntry {
            path: file.to_path_buf(),
            end_offset,
            first_seq,
            entry: Box::new(entry.clone()),
        });
        Ok(())
    })
}

/// Installs the archive entry sink on `session` when search archiving is on and the run saves a
/// session; the pass backfills what a dropped push missed. `agent_dir` is the run's agent dir.
pub(crate) fn install_archive_sink(
    session: &mut frank_session::session::SessionManager,
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    no_session: bool,
) {
    let search = settings.get::<frank_settings::session_search::SessionSearchSettings>();
    if !search.enabled || no_session {
        return;
    }
    if let Ok(path) = frank_archive::session_archive::archive_path(agent_dir, search.archive_path.as_deref()) {
        session.set_entry_sink(archive_entry_sink(
            path,
            search.archive_busy_timeout_ms,
            frank_archive::session_archive::archive_roles(settings),
        ));
    }
}
