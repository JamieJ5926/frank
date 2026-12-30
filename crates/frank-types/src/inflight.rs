//! The open model request of a lane, metered while it waits: bytes sent, bytes received and the
//! time of the last chunk. A provider writes it at its send and read sites; the daemon reads it
//! into the lane row. No lock: each field is an atomic, read and written with `Ordering::Relaxed`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::now_ms;

/// The meter for one lane's model request. `since_ms` 0 means no request is open.
#[derive(Debug, Default)]
pub struct InflightMeter {
    since_ms: AtomicU64,
    bytes_out: AtomicU64,
    bytes_in: AtomicU64,
    last_chunk_ms: AtomicU64,
}

impl InflightMeter {
    /// A request was sent: it opens now, with `bytes_out` sent and nothing received yet.
    pub fn begin(&self, bytes_out: u64) {
        self.bytes_out.store(bytes_out, Ordering::Relaxed);
        self.bytes_in.store(0, Ordering::Relaxed);
        self.last_chunk_ms.store(0, Ordering::Relaxed);
        self.since_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// A raw chunk arrived: `bytes` more received, and the last chunk is now.
    pub fn received(&self, bytes: u64) {
        self.bytes_in.fetch_add(bytes, Ordering::Relaxed);
        self.last_chunk_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// The request ended: no request is open.
    pub fn end(&self) {
        self.since_ms.store(0, Ordering::Relaxed);
    }

    /// The open request's figures, or `None` when no request is open.
    pub fn snapshot(&self) -> Option<InflightSnapshot> {
        let since_ms = self.since_ms.load(Ordering::Relaxed);
        if since_ms == 0 {
            return None;
        }
        let last_chunk_ms = match self.last_chunk_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(ms),
        };
        Some(InflightSnapshot {
            since_ms,
            bytes_out: self.bytes_out.load(Ordering::Relaxed),
            bytes_in: self.bytes_in.load(Ordering::Relaxed),
            last_chunk_ms,
        })
    }
}

/// Ends the lane's open-request meter when its call returns: on Ok, on Err, or when the future is dropped.
pub struct InflightGuard(pub Arc<InflightMeter>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// One open request as the meter last saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InflightSnapshot {
    pub since_ms: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub last_chunk_ms: Option<u64>,
}
