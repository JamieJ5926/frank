//! One record per HTTP attempt: what was asked, what came back, what it cost and how long it took.
//! Every unknown is `None`, never a zero.

use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::{Cost, StopReason, Tool, Usage};

/// What a call was for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Purpose {
    /// A model call inside a turn.
    #[default]
    Turn,
    /// A summary call made by compaction.
    Compaction,
    /// A memory extraction call made when a session ends or compacts.
    Memory,
    /// The advisor's review of a finished run.
    Advisor,
}

/// How one attempt ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    #[default]
    Ok,
    /// The attempt failed. A retry may follow it.
    Error,
    /// The caller cancelled the attempt.
    Aborted,
}

/// Where the recorded `cost` came from. Measured and looked-up money never share a column unlabelled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CostSource {
    /// No cost could be known: a token count or a price was missing.
    #[default]
    Unknown,
    /// The provider reported the charge on the wire. No provider in Frank sends one yet.
    Provider,
    /// Computed from the catalog row's prices.
    Catalog,
    /// The row carries no price at all, so the call cannot be priced.
    Unpriced,
}

/// What kind of failure one attempt hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorClass {
    /// No response arrived.
    Transport,
    /// HTTP 401.
    Unauthorized,
    /// HTTP 429.
    RateLimited,
    /// A 4xx status other than 401 and 429.
    Client,
    /// A 5xx status.
    Server,
    /// The body named an exhausted quota or budget, whatever the status.
    Limit,
    /// The reply itself failed: a provider error chunk, an unparseable chunk, or a missing finish reason.
    Provider,
}

/// When each moment of one attempt happened, in Unix milliseconds. A field stays unset when its moment never came.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Timing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_start_ms: Option<u64>,
    /// The first text delta. Unset when the reply has no text, as a tool-only turn has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// The first delta of any kind: reasoning, signature, tool input or text. Unset on a record an
    /// older build wrote, where `decode_ms` falls back to `first_token_ms`, which then held this stamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_output_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_ms: Option<u64>,
}

impl Timing {
    /// Request start to first token. `None` when either moment is unset or the clock stepped back.
    pub fn ttft_ms(&self) -> Option<u64> {
        self.first_token_ms?.checked_sub(self.request_start_ms?)
    }

    /// First output to done: the span decode runs over.
    pub fn decode_ms(&self) -> Option<u64> {
        self.done_ms?
            .checked_sub(self.first_output_ms.or(self.first_token_ms)?)
    }

    /// Request start to done.
    pub fn total_ms(&self) -> Option<u64> {
        self.done_ms?.checked_sub(self.request_start_ms?)
    }
}

/// Tokens per second over `window_ms`, the one rate every surface reports: the footer, the panel
/// and `frank usage`. `None` for an unknown count, an unknown window or a 0 ms window.
pub fn tokens_per_second(tokens: Option<u64>, window_ms: Option<u64>) -> Option<f64> {
    let window_ms = window_ms.filter(|&ms| ms > 0)?;
    Some(tokens? as f64 * 1000.0 / window_ms as f64)
}

/// The context window at the time of the call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFill {
    /// Tokens in the context once the reply landed: the reply's `totalTokens`, as the footer counts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    /// The catalog row's `contextWindow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The billing basis of one call. `None` on a field means unknown or a legacy entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingBasis {
    /// Cash or per-use billing.
    Metered,
    /// Plan, local, or otherwise no per-call bill.
    NotMetered,
}

impl BillingBasis {
    /// The call-table representation of this billing basis (`1` for metered, `0` for not metered).
    pub fn db_value(self) -> i64 {
        match self {
            Self::Metered => 1,
            Self::NotMetered => 0,
        }
    }
}

/// One HTTP attempt. The session journal entry supplies its id, parent and timestamp.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Call {
    pub purpose: Purpose,
    /// The child lane that made this call, `<root session id>#<child id>`. `None` on the session's own calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    pub provider: String,
    pub api: String,
    /// The account label the call drew its key from, never key material.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub model_requested: String,
    /// The model the provider says it served, from the reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_served: Option<String>,
    /// The configured chain name, when the run is on a chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
    /// The chain step index, when the run is on a chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hop: Option<u16>,
    /// 0 for the first send of a model call.
    pub attempt: u16,
    pub usage: Usage,
    /// The charge for this attempt. `cost_source` says where it came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    pub cost_source: CostSource,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    /// The rate-limit headers the provider sent on a failed call, as a compact JSON object of header
    /// name to value. Unset on a call that succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_class: Option<ErrorClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    pub timing: Timing,
    pub context: ContextFill,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_fingerprint: Option<String>,
    /// Some(true/false) = whether the Responses request actually carried the session-id affinity
    /// header; None = unknown (non-Responses protocol or entry predating the field). Only the
    /// bool is stored, never the header/key value itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affinity_header_sent: Option<bool>,
    /// `Some(Metered)` = cash/per-use billing, `Some(NotMetered)` = plan/local/no per-call bill,
    /// `None` = unknown or legacy entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billed: Option<BillingBasis>,
}

/// Where a provider reports one `Call` per HTTP send. `attempt` is the send number the caller is on,
/// 0 for the first, and `purpose` is what the call is for.
pub struct Ledger<'a> {
    pub attempt: u16,
    pub purpose: Purpose,
    pub calls: &'a mut Vec<Call>,
    /// The lane's meter for the open request, when a lane sends it. A provider reads it as `as_deref()`.
    pub inflight: Option<std::sync::Arc<crate::inflight::InflightMeter>>,
    /// The id of the lane that sends the request, as its daemon lists it. `None` for a call no lane makes.
    pub lane: Option<std::sync::Arc<str>>,
    /// The adapter's credential billing classification, inherited by stream timeout records.
    pub billed: Option<BillingBasis>,
}

impl<'a> Ledger<'a> {
    pub fn new(attempt: u16, purpose: Purpose, calls: &'a mut Vec<Call>) -> Self {
        Self {
            attempt,
            purpose,
            calls,
            inflight: None,
            lane: None,
            billed: None,
        }
    }

    pub fn push(&mut self, call: Call) {
        self.calls.push(call);
    }
}

/// 8 hex of FNV-1a over the compact JSON of the system prompt and every tool definition given, in the order given.
pub fn prompt_fingerprint<'a>(
    system_prompt: &str,
    tools: impl IntoIterator<Item = &'a Tool>,
) -> String {
    let mut hasher = crate::hash::Fnv1a32::new();
    hasher
        .write_all(b"{\"system\":")
        .expect("prompt fingerprint");
    serde_json::to_writer(&mut hasher, system_prompt).expect("prompt fingerprint");
    hasher
        .write_all(b",\"tools\":[")
        .expect("prompt fingerprint");
    for (index, tool) in tools.into_iter().enumerate() {
        if index > 0 {
            hasher.write_all(b",").expect("prompt fingerprint");
        }
        serde_json::to_writer(&mut hasher, tool).expect("prompt fingerprint");
    }
    hasher.write_all(b"]}").expect("prompt fingerprint");
    format!("{:08x}", hasher.finish())
}
