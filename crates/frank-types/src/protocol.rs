use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Terminal {
    Answer,
    Error,
    Cancelled,
    BudgetExceeded,
}

/// One session's operator row, folded from records the daemon holds: the
/// per-session counters it tracks live and the transcript events the session
/// engine already appended.
///
/// Every optional field is `None` when no record exists for it, never a zero
/// or an empty string standing in for one. The renderer prints an absent
/// marker naming the missing record, so a partial row reads as partial
/// without reading the source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session: String,
    /// The daemon answered on its socket.
    pub live: bool,
    /// A run task is in flight on this session.
    pub running: bool,
    /// A run is in flight and its transcript head moved inside the streaming window.
    pub streaming: bool,
    /// This session's run was interrupted (recovered from a journal rather
    /// than attached to a live engine). Absent in older payloads: false.
    #[serde(default)]
    pub interrupted: bool,
    /// Current transcript tail sequence.
    pub head_seq: u64,
    /// Seconds since the last transcript advance this process observed.
    /// `None` until the first event it observed.
    #[serde(default)]
    pub advance_age_s: Option<u64>,
    /// Seconds since the daemon built this session's run engine. The engine
    /// measures its wall budget from that same construction.
    pub engine_age_s: u64,
    /// Loop-scoped run id stamped on every event of this session.
    pub run_id: String,
    /// Lane recorded on the newest `Meter` event; `None` when none exists.
    #[serde(default)]
    pub lane: Option<String>,
    /// Model that made the newest recorded provider call.
    #[serde(default)]
    pub model: Option<String>,
    /// Completed turns: one `TerminalDone` per turn.
    pub turns: u64,
    /// `ToolCall` events recorded in this session's transcript.
    pub tool_calls: u64,
    /// Tool calls with no recorded result yet, oldest first.
    #[serde(default)]
    pub tools_in_flight: Vec<String>,
    /// Input tokens folded across recorded `Meter` events. `None` when no
    /// call stated a count: an unknown count is never reported as zero.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    /// Provider-reported charge folded across recorded calls. Frank derives no
    /// prices, so `None` means no route stated a charge.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Newest recorded terminal outcome.
    #[serde(default)]
    pub outcome: Option<Terminal>,
    /// Variant name of the newest recorded event.
    #[serde(default)]
    pub last_event: Option<String>,
    /// Generation span of the newest stamped call, `done_ms - first_token_ms`.
    #[serde(default)]
    pub gen_ms: Option<u64>,
    /// Seconds since the newest recorded provider call finished. `None` when
    /// no call recorded a completion stamp. This is the stall signal for the
    /// provider side, where `advance_age_s` covers the transcript side.
    #[serde(default)]
    pub done_age_s: Option<u64>,
    /// Admitted wall budget for one engine, seconds.
    pub wall_secs: u64,
    /// Admitted tool-call budget for one engine.
    pub max_tool_calls: u64,
    /// The newest recorded `Fault` message, `None` when the session recorded none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Device inventory and live resource snapshot reported by the daemon host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceReport {
    pub host: String,
    pub role: String,
    pub collected_ms: u64,
    pub cpu_per_core: Vec<f32>,
    pub load_avg: (f32, f32, f32),
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    #[serde(default)]
    pub swap_used_bytes: u64,
    #[serde(default)]
    pub swap_total_bytes: u64,
    #[serde(default)]
    pub cache_bytes: u64,
    pub disks: Vec<DiskRow>,
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    #[serde(default)]
    pub gate_slots: Option<(u32, u32)>,
    pub gpu: Option<GpuRow>,
    pub processes: Vec<ProcRow>,
    pub local_models: Vec<ModelRow>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskRow {
    pub mount: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuRow {
    pub name: String,
    pub mem_total_mib: u64,
    pub mem_used_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub util_pct: Option<f32>,
    pub temp_c: f32,
    #[serde(default)]
    pub watts: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcRow {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f32,
    pub mem_bytes: u64,
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    pub name: String,
    pub engine: String,
    pub port: u16,
    pub state: String,
    pub ctx: Option<u64>,
    pub tok_s: Option<f32>,
}

