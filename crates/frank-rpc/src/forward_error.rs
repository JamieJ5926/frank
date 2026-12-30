use frank_fmt::text::first_nonblank_line;
use serde::{Deserialize, Serialize};

/// Why the last ssh attempt ended, parsed from its exit and stderr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardError {
    /// The ssh program is not installed or not on `PATH`.
    SshMissing,
    /// The host key is unknown or changed. With `StrictHostKeyChecking=yes` ssh never adds it.
    HostKey(String),
    /// The ssh login was refused: no key, wrong key, or a password prompt under `BatchMode`.
    AuthDenied(String),
    /// ssh connected but could not set up the stream-local forward, or never created the local
    /// socket in time.
    ForwardFailed(String),
    /// ssh was alive and its socket existed, but the hello probes through it went unanswered. The
    /// supervisor killed it.
    NoHello,
    /// ssh exited for another reason. `stderr_tail` is the last of its stderr.
    Exited {
        code: Option<i32>,
        stderr_tail: String,
    },
}

impl ForwardError {
    /// Classify an ssh exit. The exit code decides first: 127 is a missing program and 126 a
    /// program that is not executable, both from the `sh` wrapper. Then the first matching line of
    /// stderr wins, in the order host key, auth, forward.
    pub fn from_exit(code: Option<i32>, stderr_tail: &str) -> Self {
        match code {
            Some(127) => return Self::SshMissing,
            Some(126) => {
                let line = first_nonblank_line(stderr_tail).unwrap_or_default();
                return Self::ForwardFailed(format!("ssh not executable: {line}"));
            }
            _ => {}
        }
        let find = |needles: &[&str]| {
            stderr_tail
                .lines()
                .find(|line| needles.iter().any(|needle| line.contains(needle)))
                .map(|line| line.trim().to_string())
        };
        if let Some(line) = find(&[
            "Host key verification failed",
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
        ]) {
            return Self::HostKey(line);
        }
        if let Some(line) = find(&["Permission denied"]) {
            return Self::AuthDenied(line);
        }
        if let Some(line) = find(&[
            "Could not request local forwarding",
            "forwarding failed",
            "Address already in use",
            "cannot listen to",
        ]) {
            return Self::ForwardFailed(line);
        }
        Self::Exited {
            code,
            stderr_tail: stderr_tail.trim().to_string(),
        }
    }
}

impl std::fmt::Display for ForwardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SshMissing => write!(f, "ssh is not installed"),
            Self::HostKey(line) => write!(f, "host key: {line}"),
            Self::AuthDenied(line) => write!(f, "ssh auth denied: {line}"),
            Self::ForwardFailed(line) => write!(f, "forward failed: {line}"),
            Self::NoHello => write!(f, "ssh is alive but no hello got through"),
            Self::Exited { code, stderr_tail } => {
                match code {
                    Some(code) => write!(f, "ssh exited {code}")?,
                    None => write!(f, "ssh killed by a signal")?,
                }
                if !stderr_tail.is_empty() {
                    write!(f, ": {stderr_tail}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ForwardError {}
