//! Held tool calls waiting for an interactive approval verdict.
//!
//! The Ask branch in `SafetyGate` parks one entry per held call, keyed by
//! tool call id, and awaits its verdict. The chat row answers by call id, so
//! a verdict releases exactly the call its row was raised for. Each entry is
//! consumed exactly once.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::task::{Context, Poll};

use tokio::sync::oneshot;

/// What a held call is told: a person's answer, or that no client was attached to give one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Answer(bool),
    Unattended,
}

/// A registered waiter. The generation tags each insert, so a waiter removes
/// only its own entry and never a newer one held under the same call id.
struct Held {
    session_id: String,
    generation: u64,
    verdict_tx: oneshot::Sender<Verdict>,
}

static PENDING: LazyLock<Mutex<HashMap<String, Held>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);

fn registry() -> MutexGuard<'static, HashMap<String, Held>> {
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Verdict waiter for one held call. Dropping it before a verdict unregisters
/// its own entry, so a cancelled call cannot leave a stale sender behind.
pub struct PendingVerdict {
    tool_call_id: String,
    generation: u64,
    verdict_rx: oneshot::Receiver<Verdict>,
}

/// Hold `tool_call_id` of `session_id` until [`resolve`] delivers a verdict for that call.
pub fn insert(session_id: &str, tool_call_id: &str) -> PendingVerdict {
    let (verdict_tx, verdict_rx) = oneshot::channel();
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    registry().insert(
        tool_call_id.to_string(),
        Held {
            session_id: session_id.to_string(),
            generation,
            verdict_tx,
        },
    );
    PendingVerdict {
        tool_call_id: tool_call_id.to_string(),
        generation,
        verdict_rx,
    }
}

/// How many held calls of `session_id` wait for a verdict.
pub fn waiting(session_id: &str) -> usize {
    registry()
        .values()
        .filter(|held| held.session_id == session_id)
        .count()
}

impl Future for PendingVerdict {
    type Output = Result<Verdict, oneshot::error::RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().verdict_rx).poll(cx)
    }
}

impl Drop for PendingVerdict {
    fn drop(&mut self) {
        let mut pending = registry();
        if pending
            .get(&self.tool_call_id)
            .is_some_and(|held| held.generation == self.generation)
        {
            pending.remove(&self.tool_call_id);
        }
    }
}

/// Release the held call `tool_call_id` with no answer, because no client was attached to give one.
/// Nobody decided, so the caller records no verdict on the ticket. Returns `false` when no call with
/// that id is held.
pub fn resolve_unattended(tool_call_id: &str) -> bool {
    deliver(tool_call_id, Verdict::Unattended)
}

fn deliver(tool_call_id: &str, verdict: Verdict) -> bool {
    registry().remove(tool_call_id).is_some_and(|held| {
        // A dropped receiver means the held call is already gone.
        let _ = held.verdict_tx.send(verdict);
        true
    })
}
