//! The spending limits of one run: tool calls and model requests. The loop takes from a
//! `Budget` before it runs a call or sends a request, so a limit holds inside one batch of
//! calls, not only between batches.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering::Relaxed};

/// Which limit a run spent. The first one crossed is the one named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpentKind {
    ToolCalls,
    Requests,
    Wall,
}

impl SpentKind {
    /// The limit's name as a status line gives it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCalls => "tool calls",
            Self::Requests => "model requests",
            Self::Wall => "wall time",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::ToolCalls => 1,
            Self::Requests => 2,
            Self::Wall => 3,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::ToolCalls),
            2 => Some(Self::Requests),
            3 => Some(Self::Wall),
            _ => None,
        }
    }
}

/// What a run may still spend. Clones share one set of counters.
#[derive(Clone)]
pub struct Budget(Arc<Inner>);

struct Inner {
    tool_calls: AtomicU32,
    /// The tool-call cap `Budget::new` was given, `None` when the run has none.
    tool_call_cap: Option<u32>,
    /// The requests sent so far.
    requests: AtomicU32,
    /// The most requests the run may send, `UNLIMITED` when it has no cap.
    request_cap: AtomicU32,
    /// `SpentKind::code` of the first limit spent, or 0 while the run is inside its budget.
    spent: AtomicU8,
    unexecuted: String,
}

/// The counter value of a limit that is not set.
const UNLIMITED: u32 = u32::MAX;

impl Default for Budget {
    fn default() -> Self {
        Self::unlimited()
    }
}

impl Budget {
    /// No limit.
    pub fn unlimited() -> Self {
        Self::new(None, None, String::new())
    }

    /// `unexecuted` is the reason a refused call's result carries.
    pub fn new(
        tool_calls: Option<u32>,
        requests: Option<u32>,
        unexecuted: impl Into<String>,
    ) -> Self {
        Self(Arc::new(Inner {
            tool_calls: AtomicU32::new(tool_calls.unwrap_or(UNLIMITED)),
            tool_call_cap: tool_calls,
            requests: AtomicU32::new(0),
            request_cap: AtomicU32::new(requests.unwrap_or(UNLIMITED)),
            spent: AtomicU8::new(0),
            unexecuted: unexecuted.into(),
        }))
    }

    /// The first limit crossed, or `None` while the run is inside its budget.
    pub fn spent(&self) -> Option<SpentKind> {
        SpentKind::from_code(self.0.spent.load(Relaxed))
    }

    /// Records a spent limit. A later limit does not replace the first one.
    pub fn spend(&self, kind: SpentKind) {
        let _ = self
            .0
            .spent
            .compare_exchange(0, kind.code(), Relaxed, Relaxed);
    }

    /// The reason a refused call's result carries.
    pub fn unexecuted(&self) -> &str {
        &self.0.unexecuted
    }

    /// The tool-call cap the run was given, `None` when it has none.
    pub fn tool_call_cap(&self) -> Option<u32> {
        self.0.tool_call_cap
    }

    /// The tool calls taken so far and the cap, `None` when the run has no cap: the cap less the
    /// counter's remainder.
    pub fn tool_calls_taken(&self) -> Option<(u32, u32)> {
        let cap = self.0.tool_call_cap?;
        let left = self.0.tool_calls.load(Relaxed);
        Some((cap.saturating_sub(left), cap))
    }

    /// How many of `wanted` calls may run now, and how many are refused.
    pub fn take_tool_calls(&self, wanted: usize) -> (usize, usize) {
        let mut runs = wanted;
        let _ = self.0.tool_calls.try_update(Relaxed, Relaxed, |left| {
            if left == UNLIMITED {
                runs = wanted;
                return Some(left);
            }
            runs = wanted.min(left as usize);
            Some(left - runs as u32)
        });
        let refused = wanted - runs;
        if refused > 0 {
            self.spend(SpentKind::ToolCalls);
        }
        (runs, refused)
    }

    /// Sets the request cap, `None` for no cap. The requests already sent count against it.
    pub fn set_request_cap(&self, cap: Option<u32>) {
        self.0.request_cap.store(cap.unwrap_or(UNLIMITED), Relaxed);
    }

    /// Whether one more model request may be sent.
    pub fn take_request(&self) -> bool {
        let cap = self.0.request_cap.load(Relaxed);
        let taken = self.0.requests.try_update(Relaxed, Relaxed, |sent| {
            (cap == UNLIMITED || sent < cap).then(|| sent.saturating_add(1))
        });
        if taken.is_err() {
            self.spend(SpentKind::Requests);
        }
        taken.is_ok()
    }
}
