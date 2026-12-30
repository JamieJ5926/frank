use anyhow::Result;
use std::time::{Duration, Instant};
use tokio::task::{JoinError, JoinHandle};

/// The Models tab's rows: the catalog with its token totals, the role rows, the file rows with the
/// paths a save writes, and when they were read. A publish draws these, so it never parses
/// `models.toml` or queries the metrics index itself.
#[derive(Default)]
pub(in crate::app) struct ModelsCache {
    pub(in crate::app) at: Option<Instant>,
    pub(in crate::app) catalog: Vec<frank_runtime::panel::CatalogModel>,
    pub(in crate::app) roles: Vec<frank_panel_wire::RoleRowView>,
    pub(in crate::app) files: super::panel::FileCache,
    pub(in crate::app) usage: UsageRead,
    /// Whether a pull has run with the tab open, which is when the token totals are first read.
    pub(in crate::app) totals_asked: bool,
    /// Why the last pull could not read the settings layer or the token totals, when it could not.
    /// The tab draws it under its table and the transcript says it once.
    pub(in crate::app) error: Option<String>,
}
/// The Models tab's token totals, which `catch_up` reads by indexing every session journal the
/// metrics index has not seen: seconds on a full store. The read therefore runs on a blocking
/// thread and the tab's rows publish without it. The totals land on a later publish, which redraws
/// the rows they change.
#[derive(Default)]
pub(in crate::app) struct UsageRead {
    totals: Option<std::collections::BTreeMap<String, u64>>,
    at: Option<Instant>,
    task: Option<JoinHandle<Result<std::collections::BTreeMap<String, u64>>>>,
}
impl UsageRead {
    /// Starts a read when one is due: none is in flight and `every` has passed since the last one.
    pub(in crate::app) fn start<F>(&mut self, every: Duration, run: F)
    where
        F: FnOnce() -> Result<std::collections::BTreeMap<String, u64>> + Send + 'static,
    {
        if self.task.is_some() || self.at.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        self.at = Some(Instant::now());
        self.task = Some(tokio::task::spawn_blocking(run));
    }

    /// The read in flight, for the chat loop to await.
    pub(in crate::app) fn task(
        &mut self,
    ) -> &mut Option<JoinHandle<Result<std::collections::BTreeMap<String, u64>>>> {
        &mut self.task
    }

    /// The totals to draw, `None` until a read lands.
    pub(in crate::app) fn totals(&self) -> Option<std::collections::BTreeMap<String, u64>> {
        self.totals.clone()
    }

    /// Takes the finished read. A failure leaves no totals to draw, so the `TOKENS` cells read
    /// empty until a read lands, and returns the message the tab owes for it.
    pub(in crate::app) fn finish(
        &mut self,
        joined: std::result::Result<Result<std::collections::BTreeMap<String, u64>>, JoinError>,
    ) -> Option<String> {
        self.task = None;
        match joined {
            Ok(Ok(totals)) => {
                self.totals = Some(totals);
                None
            }
            Ok(Err(cause)) => {
                self.totals = None;
                Some(format!("the token totals could not be read: {cause:#}"))
            }
            Err(cause) => {
                self.totals = None;
                Some(format!("the token totals could not be read: {cause}"))
            }
        }
    }
}
