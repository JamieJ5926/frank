//! A named service: a long-lived process the session supervises by name, started by a `bash` call
//! whose `name` argument reaches it through the same registry that holds background jobs. This
//! module holds the readiness policy, the name check, and the wait. The registry holds the process.

use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use frank_machine::host::bash_config::BashConfig;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::jobs::Jobs;

/// A service's readiness conditions, as the call wrote them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReadyArgs {
    /// Regex matched against the service's output.
    log: Option<String>,
    /// TCP port the service must accept a connection on.
    port: Option<u32>,
    /// Host the port is checked on; the `[bash] serviceReadyHost` key when the call names none.
    host: Option<String>,
    /// Seconds the conditions get; the `[bash] serviceReadyTimeoutSecs` key when the call names none.
    timeout: Option<f64>,
}

/// The readiness conditions a start waits on, with every default resolved and the regex compiled.
#[derive(Debug)]
pub(crate) struct ReadySpec {
    log: Option<Regex>,
    port: Option<(String, u16)>,
    timeout: Duration,
}

/// How a readiness wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    Ready,
    /// The process exited before every condition passed.
    Exited(i32),
    /// The conditions did not all pass inside `ready.timeout`; the process is still running.
    TimedOut,
}

/// The longest service name, in bytes, that `proc://` addresses.
pub const SERVICE_NAME_MAX: usize = 48;

/// The service name a call names, checked against the shape `proc://` can address. A blank name is
/// no name, which selects finite-command mode.
pub(crate) fn name_of(raw: &str) -> Result<Option<&str>> {
    let name = raw.trim();
    if name.is_empty() {
        return Ok(None);
    }
    let mut chars = name.chars();
    let starts_well = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric());
    let fits = name.len() <= SERVICE_NAME_MAX
        && starts_well
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !fits {
        bail!(
            "Invalid service name {name:?}: use 1-{SERVICE_NAME_MAX} letters, digits, dots, underscores or \
             hyphens, starting with a letter or digit"
        );
    }
    Ok(Some(name))
}

/// The readiness conditions a start waits on, or `None` when the call sets none.
pub(crate) fn ready_spec(
    args: Option<ReadyArgs>,
    config: &BashConfig,
) -> Result<Option<ReadySpec>> {
    let Some(args) = args else {
        return Ok(None);
    };
    if args.log.is_none() && args.port.is_none() {
        bail!("ready requires log or port");
    }
    let log = match args.log {
        None => None,
        Some(pattern) if pattern.trim().is_empty() => bail!("ready.log must be a nonblank regex"),
        Some(pattern) => Some(
            RegexBuilder::new(&pattern)
                // The pattern is matched against several lines at once, so `^` and `$` mean line ends.
                .multi_line(true)
                .crlf(true)
                .build()
                .map_err(|error| anyhow::anyhow!("Invalid readiness regex {pattern:?}: {error}"))?,
        ),
    };
    let port = match args.port {
        None => None,
        Some(port) => {
            let port = u16::try_from(port)
                .ok()
                .filter(|port| *port >= 1)
                .ok_or_else(|| anyhow::anyhow!("ready.port must be an integer from 1 to 65535"))?;
            let host = args
                .host
                .as_deref()
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .unwrap_or(&config.service_ready_host)
                .to_owned();
            Some((host, port))
        }
    };
    let timeout = match args.timeout {
        None => config.service_ready_timeout_secs,
        Some(secs) => {
            if !secs.is_finite() || secs <= 0.0 {
                bail!("ready.timeout must be a finite number of seconds greater than 0");
            }
            secs.min(config.max_timeout_secs)
        }
    };
    Ok(Some(ReadySpec {
        log,
        port,
        timeout: Duration::from_secs_f64(timeout),
    }))
}

/// What a start says it waited on, in the words the reply uses.
impl ReadySpec {
    /// Refuses a start whose `ready.port` another process already serves: the wait would take that
    /// listener for the service and report it ready.
    pub(super) async fn require_free_port(&self, budget: Duration) -> Result<()> {
        if let Some((host, port)) = &self.port
            && port_open(host, *port, budget).await
        {
            bail!("port {port} already accepts connections before the service started");
        }
        Ok(())
    }

    pub(crate) fn describe(&self, config: &BashConfig) -> String {
        let mut parts = Vec::new();
        if let Some(log) = &self.log {
            parts.push(format!("output matching /{}/", log.as_str()));
        }
        if let Some((host, port)) = &self.port {
            let host = if host == &config.service_ready_host {
                String::new()
            } else {
                format!(" {host}")
            };
            parts.push(format!("port {port}{host}"));
        }
        format!(
            "{} within {}s",
            parts.join(" and "),
            self.timeout.as_secs_f64()
        )
    }
}

/// Waits until every condition passes, the process exits, or the readiness deadline passes. The
/// wait polls the registry at `bash.jobPollIntervalMs`, the same interval a job wait uses.
pub(crate) async fn wait(
    jobs: &Jobs,
    id: &str,
    spec: &ReadySpec,
    chunk_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Readiness> {
    let poll = Duration::from_millis(jobs.config().poll_interval_ms);
    let chunk = chunk_bytes.max(1);
    let started = Instant::now();
    let mut offset = 0u64;
    let mut window = Vec::new();
    let mut logged = false;
    loop {
        if cancel.is_cancelled() {
            bail!("Command aborted");
        }
        if let Some(code) = jobs.settled_code(id)? {
            return Ok(Readiness::Exited(code));
        }
        let log_ready = match &spec.log {
            None => true,
            Some(pattern) => {
                while !logged {
                    let (_, fresh) = jobs.capture_since(id, offset, chunk).await?;
                    if fresh.is_empty() {
                        break;
                    }
                    offset += fresh.len() as u64;
                    window.extend_from_slice(&fresh);
                    logged = pattern.is_match(&String::from_utf8_lossy(&window));
                    if let Some(newline) = window.iter().rposition(|&byte| byte == b'\n') {
                        window.drain(..=newline);
                    }
                    if window.len() > chunk {
                        window.drain(..window.len() - chunk);
                    }
                }
                logged
            }
        };
        let port_ready = match &spec.port {
            None => true,
            Some((host, port)) => port_open(host, *port, poll).await,
        };
        if log_ready && port_ready {
            return Ok(Readiness::Ready);
        }
        if started.elapsed() >= spec.timeout {
            return Ok(Readiness::TimedOut);
        }
        sleep(poll).await;
    }
}

/// Whether a TCP connection to the host and port is accepted inside the poll interval. The resolve
/// and connect run on the blocking pool, so a guest that never answers cannot stall the wait.
async fn port_open(host: &str, port: u16, budget: Duration) -> bool {
    let target = format!("{host}:{port}");
    let attempt = tokio::task::spawn_blocking(move || {
        let Ok(addresses) = target.to_socket_addrs() else {
            return false;
        };
        addresses
            .into_iter()
            .any(|address| std::net::TcpStream::connect_timeout(&address, budget).is_ok())
    });
    matches!(attempt.await, Ok(true))
}
