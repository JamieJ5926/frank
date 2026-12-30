//! The cancels a client could not deliver because this daemon did not answer
//! (`frank_rpc::lane_client::OwedCancel`), applied at start before any lane resumes.
//!
//! Source: none (new code)

use frank_rpc::lane_client::{OWED_CANCELS_DIR, OwedCancel};

use super::*;
use crate::orch::CANCELLED_BY_PARENT;

impl LaneRuntime {
    /// Apply each owed cancel under `dir` through the owner check a live cancel gets, and remove its
    /// file once the rows are stored. A file that cannot be read is reported and left.
    pub(super) fn apply_owed_cancels(self: &Rc<Self>, dir: &Path) {
        let folder = dir.join(OWED_CANCELS_DIR);
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "frank-daemon: owed cancels in {} not read: {error}",
                        folder.display()
                    );
                }
                return;
            }
        };
        let mark = self.orch.borrow().write_mark();
        let mut applied = Vec::new();
        // A write in progress is a `.tmp` sibling, not yet a cancel.
        for path in entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        {
            let read = std::fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| Ok(serde_json::from_slice::<OwedCancel>(&bytes)?));
            let owed = match read {
                Ok(owed) => owed,
                Err(error) => {
                    eprintln!(
                        "frank-daemon: owed cancel {} not read: {error:#}",
                        path.display()
                    );
                    continue;
                }
            };
            let admitted = self
                .orch
                .borrow()
                .lane(&owed.lane)
                .and_then(|lane| lane.started_at);
            if admitted.is_some_and(|at| at > owed.asked_at) {
                eprintln!(
                    "frank-daemon: owed cancel of lane {} dropped: the lane under that id started after it was asked",
                    owed.lane
                );
            } else {
                match self.cancel(&owed.lane, CANCELLED_BY_PARENT, owed.session.as_deref()) {
                    Ok(()) => eprintln!(
                        "frank-daemon: lane {} cancelled, as asked while the daemon did not answer",
                        owed.lane
                    ),
                    Err(why) => eprintln!(
                        "frank-daemon: owed cancel of lane {} not applied: {why}",
                        owed.lane
                    ),
                }
            }
            applied.push(path);
        }
        let written = self.orch.borrow().persisted_span(mark);
        crate::slow_step::spawn_named("resume_owed_cancels", async move {
            // Rows that were not stored keep their files, and the next start applies them again.
            if let Err(error) = written.await {
                eprintln!("frank-daemon: owed cancels kept: {error}");
                return;
            }
            for path in applied {
                if let Err(error) = std::fs::remove_file(&path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!(
                        "frank-daemon: owed cancel {} not removed: {error}",
                        path.display()
                    );
                }
            }
        });
    }
}
