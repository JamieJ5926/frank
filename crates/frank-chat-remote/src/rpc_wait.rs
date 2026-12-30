//! Provenance for daemon RPC waits. Waits recorded while the calling thread is in a key
//! phase go to a separate key bucket; all other waits go to the global bucket. The flag is
//! thread-local: the chat loop runs inside a `LocalSet` (see `frank-cli`'s `run_local` and
//! the interactive arm of `run_session`), so inline key-phase awaits and `spawn_local`
//! tasks run on that thread and are seen. A wait that completes on another thread (a
//! `tokio::spawn` worker) misses the flag and lands in the global bucket. The stall
//! commit drains only the bucket its phase names: input lines drain the key bucket,
//! other phases drain the global one; the other bucket is left for its own next line.

use std::cell::Cell;
use std::sync::{Mutex, PoisonError};

/// The daemon RPC waits since the last stall line took them: their sum, and the wire type and
/// milliseconds of the slowest. One lock, so a line never pairs one RPC's time with another's name.
#[derive(Default)]
struct RpcWaits {
    total_ms: u64,
    slowest: Option<(String, u64)>,
}
static RPC_WAITS: Mutex<RpcWaits> = Mutex::new(RpcWaits {
    total_ms: 0,
    slowest: None,
});
/// Waits recorded while the calling thread was in a key phase, drained separately by
/// [`take_key_rpc_wait`] so a stall line can tell key-driven waits from background ones.
static KEY_RPC_WAITS: Mutex<RpcWaits> = Mutex::new(RpcWaits {
    total_ms: 0,
    slowest: None,
});

thread_local! {
    /// Nesting depth of the key phase on this thread.
    static KEY_PHASE: Cell<u32> = Cell::new(0);
}

fn in_key_phase() -> bool {
    KEY_PHASE.try_with(|phase| phase.get() > 0).unwrap_or(false)
}

/// Marks the calling thread as inside a key phase until the returned guard drops (or
/// [`exit_key_phase`] is called). Nesting is counted, so an inner guard dropping does not
/// clear an outer phase.
#[must_use = "hold the guard for the whole key phase, or call exit_key_phase"]
pub struct KeyPhaseGuard;

impl Drop for KeyPhaseGuard {
    fn drop(&mut self) {
        exit_key_phase();
    }
}

/// Enters a key phase on the calling thread. The returned guard exits it on drop.
pub fn enter_key_phase() -> KeyPhaseGuard {
    let _ = KEY_PHASE.try_with(|phase| phase.set(phase.get() + 1));
    KeyPhaseGuard
}

/// Leaves one level of key phase on the calling thread.
pub fn exit_key_phase() {
    let _ = KEY_PHASE.try_with(|phase| phase.set(phase.get().saturating_sub(1)));
}

fn add_to(waits: &Mutex<RpcWaits>, name: &str, ms: u64) {
    let mut waits = waits.lock().unwrap_or_else(PoisonError::into_inner);
    waits.total_ms += ms;
    if waits.slowest.as_ref().is_none_or(|(_, held)| ms > *held) {
        waits.slowest = Some((name.to_owned(), ms));
    }
}

/// Add the wall time of one daemon RPC of wire type `name`. While the calling thread is in
/// a key phase the wait goes to the key bucket instead of the global one. `commit` prints
/// the sum and the slowest, then clears both.
pub fn add_rpc_wait(name: &str, ms: u64) {
    if ms > 0 {
        let waits = if in_key_phase() {
            &KEY_RPC_WAITS
        } else {
            &RPC_WAITS
        };
        add_to(waits, name, ms);
    }
}

fn take(waits: &Mutex<RpcWaits>) -> (u64, String) {
    let waits = std::mem::take(&mut *waits.lock().unwrap_or_else(PoisonError::into_inner));
    let slowest = waits
        .slowest
        .map_or_else(|| "none".to_owned(), |(name, _)| name);
    (waits.total_ms, slowest)
}

pub fn take_rpc_wait() -> (u64, String) {
    take(&RPC_WAITS)
}

/// Drains only the key bucket: the waits recorded while a thread was in a key phase since
/// the last call. The global bucket is left untouched.
pub fn take_key_rpc_wait() -> (u64, String) {
    take(&KEY_RPC_WAITS)
}
