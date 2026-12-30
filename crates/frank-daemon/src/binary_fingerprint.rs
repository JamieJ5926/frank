//! Reload a running frank binary into its own executable once that executable
//! changes.
//!
//! Source: old Frank `proto/mux/frank_pane_host/src/supervised.rs` (`BinaryFingerprint`,
//! `pane_binary_fingerprint`) and `crates/frank_chat/src/self_reload.rs` (`SelfBinaryWatch`,
//! `probe_exe_with_prefix`) at f26022805. Lifted verbatim; only the module doc and the imports
//! changed. 2026-11-03: `probe_exe_with_prefix` returns the first stdout line, so the reload
//! writes its change note from the same bounded probe instead of a second `--version` run.
//! 2026-11-19: `SelfBinaryWatch::start` takes the start path from its caller (`Daemon::binary`) instead
//! of reading `current_exe()`, which names the unlinked file after an install's rename on Linux.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, os::unix::fs::MetadataExt, time::SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinaryFingerprint {
    modified: Option<SystemTime>,
    len: u64,
    device: u64,
    inode: u64,
}

impl BinaryFingerprint {
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let metadata = fs::metadata(path)?;
        Ok(Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

/// Watches the executable this chat was started from.
pub struct SelfBinaryWatch {
    binary: PathBuf,
    fingerprint: BinaryFingerprint,
}

impl SelfBinaryWatch {
    /// Watches `binary`, the path the process started from, and captures its fingerprint now.
    pub fn start(binary: PathBuf) -> std::io::Result<Self> {
        let fingerprint = BinaryFingerprint::read(&binary)?;
        Ok(Self {
            binary,
            fingerprint,
        })
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// True once per change. A failed read is not a change. The stored
    /// fingerprint moves to the new value on every change, so a failed exec
    /// does not retry on each tick.
    pub fn poll(&mut self) -> bool {
        let Ok(current) = BinaryFingerprint::read(&self.binary) else {
            return false;
        };
        if current == self.fingerprint {
            return false;
        }
        self.fingerprint = current;
        true
    }
}

/// Runs `exe --version` for any frank binary: the first stdout line must start with `prefix`.
/// Returns that first stdout line.
pub fn probe_exe_with_prefix(exe: &Path, prefix: &str) -> Result<String, String> {
    // A fresh copy of a new binary took 2.5-3.7 s on its first --version under load 33-38
    // with 0.00 s CPU; a hung start is still killed at this bound.
    const DEADLINE_SECS: u64 = 30;
    const POLL_MS: u64 = 20;
    let deadline = Duration::from_secs(DEADLINE_SECS);
    let mut child = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", exe.display()))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stdout);
                }
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                }
                if !status.success() {
                    return Err(format!(
                        "{} --version exited {status}: {}",
                        exe.display(),
                        stderr.trim()
                    ));
                }
                let first = stdout.lines().next().unwrap_or("");
                if !first.starts_with(prefix) {
                    return Err(format!(
                        "{} --version printed {first:?}, not a {prefix}version line",
                        exe.display()
                    ));
                }
                return Ok(first.to_string());
            }
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(Duration::from_millis(POLL_MS))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} --version timed out", exe.display()));
            }
            Err(error) => return Err(format!("{} --version wait failed: {error}", exe.display())),
        }
    }
}
