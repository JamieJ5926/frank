//! The Providers tab's credential read: the rows it last read, the read in flight, and at most one
//! newer read waiting for it. The read runs each credential command, so it runs on a blocking
//! thread, at most one at a time, and the panel never waits on a keychain.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use frank_archive::providers;
use frank_panel_wire::ProviderInfo;
use frank_settings::Settings;
use tokio::task::{JoinError, JoinHandle};

/// The Providers tab's rows and the read that produces them.
#[derive(Debug, Default)]
pub struct Watch {
    rows: Option<Vec<ProviderInfo>>,
    at: Option<Instant>,
    /// The `(provider, model_id)` the latest read was started for.
    read_for: Option<(String, String)>,
    /// The settings the latest read was started with.
    read_settings: Option<Settings>,
    /// The newest changed read waiting for the read in flight to finish.
    pending: Option<PendingRead>,
    /// Whether the latest finished read failed; a failure warns only on the transition.
    failed: bool,
    /// Whether the refresh key asked for a read that has not started yet.
    refresh_requested: bool,
    task: Option<JoinHandle<Result<Vec<ProviderInfo>>>>,
}

#[derive(Debug)]
struct PendingRead {
    agent_dir: PathBuf,
    settings: Settings,
    provider: String,
    model_id: String,
}

impl Watch {
    /// Starts a read when one is due: the first time the tab is looked at, then once per `every`.
    /// A different selector is due too, so the HOME marker follows a model switch, except at
    /// `every` of zero, which reads only on changed settings, [`refresh`](Self::refresh) or when
    /// the tab opens. While a read runs, a changed read waits as the single pending read and the
    /// finished read's result is discarded.
    pub fn start(
        &mut self,
        agent_dir: &Path,
        settings: &Settings,
        provider: &str,
        model_id: &str,
        every: Duration,
    ) {
        let selector_changed = match &self.read_for {
            None => true,
            Some((read_provider, read_model)) => {
                read_provider != provider || read_model != model_id
            }
        };
        let settings_changed = self.read_settings.as_ref() != Some(settings);
        let changed_due = settings_changed || (!every.is_zero() && selector_changed);
        if self.task.is_some() {
            if !selector_changed && !settings_changed {
                self.pending = None;
            } else if changed_due {
                self.pending = Some(PendingRead {
                    agent_dir: agent_dir.to_path_buf(),
                    settings: settings.clone(),
                    provider: provider.to_owned(),
                    model_id: model_id.to_owned(),
                });
            }
            return;
        }
        let due = self.refresh_requested
            || settings_changed
            || match self.at {
                None => true,
                Some(at) => !every.is_zero() && (selector_changed || at.elapsed() >= every),
            };
        if due {
            self.spawn_read(PendingRead {
                agent_dir: agent_dir.to_path_buf(),
                settings: settings.clone(),
                provider: provider.to_owned(),
                model_id: model_id.to_owned(),
            });
        }
    }

    fn spawn_read(&mut self, read: PendingRead) {
        let PendingRead {
            agent_dir,
            settings,
            provider,
            model_id,
        } = read;
        self.at = Some(Instant::now());
        self.read_for = Some((provider.clone(), model_id.clone()));
        self.read_settings = Some(settings.clone());
        self.pending = None;
        self.refresh_requested = false;
        self.task = Some(tokio::task::spawn_blocking(move || {
            providers::rows(
                &agent_dir,
                &settings,
                Some((provider.as_str(), model_id.as_str())),
            )
        }));
    }

    /// The rows the tab draws. `None` until the first read lands, and while the catalog, the
    /// accounts or a credential command cannot be read.
    pub fn rows(&self) -> Option<Vec<ProviderInfo>> {
        self.rows.clone()
    }

    /// Takes a finished read, and returns the warning a failed one owes the transcript: the first
    /// failure after a success, not every failed probe after it. A failure leaves the last rows in
    /// place. When a pending read exists, starts it and discards this result.
    pub fn finish(
        &mut self,
        joined: std::result::Result<Result<Vec<ProviderInfo>>, JoinError>,
    ) -> Option<String> {
        self.task = None;
        if let Some(pending) = self.pending.take() {
            self.spawn_read(pending);
            return None;
        }
        match joined {
            Ok(Ok(rows)) => {
                self.rows = Some(rows);
                self.failed = false;
                None
            }
            Ok(Err(error)) => {
                let warn = !self.failed;
                self.failed = true;
                warn.then(|| format!("frank: warning: reading the providers failed: {error:#}"))
            }
            Err(_) => None,
        }
    }

    /// Reads again on the next publish, for the tab's refresh key.
    pub fn refresh(&mut self) {
        self.refresh_requested = true;
    }

    /// Whether the refresh key asked for a read that has not started yet.
    pub fn refresh_requested(&self) -> bool {
        self.refresh_requested
    }

    /// The read in flight, for the chat loop to await.
    pub fn task(&mut self) -> &mut Option<JoinHandle<Result<Vec<ProviderInfo>>>> {
        &mut self.task
    }
}
