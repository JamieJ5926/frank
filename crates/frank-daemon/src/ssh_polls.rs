//! The daemon's one ssh load poll of a machine, keyed by its ssh destination. The balancer, lane
//! placement and the Devices tab read the same samples, so a destination has at most one poll in
//! flight, whoever asks.
//!
//! Source: none (new code)

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use frank_machine::machine::remote;
use frank_panel_wire::HostInfo;
use frank_settings::Settings;
use frank_settings::panel::PanelSettings;
use frank_settings::remote::RemoteSettings;
use frank_types::now_ms;

/// The ssh limits of one poll, from the settings of the reader that starts it.
#[derive(Clone, Copy)]
pub struct SshLimits {
    pub timeout: Duration,
    pub connect_timeout_secs: u64,
    pub stderr_cap: usize,
}

impl SshLimits {
    pub fn from_settings(settings: &Settings) -> Self {
        let panel = settings.get::<PanelSettings>();
        Self {
            timeout: Duration::from_millis(panel.ssh_timeout_ms),
            connect_timeout_secs: settings.get::<RemoteSettings>().connect_timeout_secs,
            stderr_cap: panel.ssh_stderr_bytes,
        }
    }
}

/// One finished poll.
pub struct Sample {
    pub finished_ms: u64,
    pub latency: Duration,
    /// The host's facts, or why the poll failed.
    pub result: Result<HostInfo, String>,
}

#[derive(Default)]
struct Host {
    /// The previous frame, which the CPU percentage and the network rates are measured from. Away
    /// with the poll while one runs.
    prev: remote::Prev,
    /// When the last poll started.
    started: Option<Instant>,
    busy: bool,
    last: Option<Arc<Sample>>,
}

/// The daemon's one handle to its ssh polls; a clone shares them.
#[derive(Clone, Default)]
pub struct SshPolls(Arc<Mutex<BTreeMap<String, Host>>>);

impl SshPolls {
    /// The last finished sample of `ssh`, without waiting. First starts a poll on its own thread
    /// when none is in flight and the last one started at least `interval` before `now`.
    pub fn read(
        &self,
        ssh: &str,
        now: Instant,
        interval: Duration,
        limits: SshLimits,
    ) -> Option<Arc<Sample>> {
        let mut hosts = self.hosts();
        let host = hosts.entry(ssh.to_owned()).or_default();
        let due = !host.busy
            && host
                .started
                .is_none_or(|at| now.duration_since(at) >= interval);
        if due {
            host.busy = true;
            host.started = Some(now);
            let mut prev = std::mem::take(&mut host.prev);
            let shared = self.clone();
            let ssh = ssh.to_owned();
            let job = move || {
                let started = Instant::now();
                let result = remote::poll(
                    &ssh,
                    limits.timeout,
                    limits.connect_timeout_secs,
                    limits.stderr_cap,
                )
                .and_then(|text| {
                    remote::host_info(&text, &mut prev)
                        .ok_or_else(|| "unreadable sample".to_owned())
                });
                let sample = Sample {
                    finished_ms: now_ms(),
                    latency: started.elapsed(),
                    result,
                };
                let mut hosts = shared.hosts();
                let host = hosts.entry(ssh).or_default();
                host.prev = prev;
                host.busy = false;
                host.last = Some(Arc::new(sample));
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let _ = handle.spawn_blocking(job);
                }
                Err(_) => {
                    std::thread::spawn(job);
                }
            }
        }
        host.last.clone()
    }

    /// The last finished sample of `ssh`. It never starts a poll.
    pub fn last(&self, ssh: &str) -> Option<Arc<Sample>> {
        self.hosts().get(ssh).and_then(|host| host.last.clone())
    }

    fn hosts(&self) -> MutexGuard<'_, BTreeMap<String, Host>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
