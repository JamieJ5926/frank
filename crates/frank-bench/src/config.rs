//! The runner's options. Every size, count, hold time, step and text the runner uses lives here with
//! its default; the scenarios read them and nothing else holds a copy.

use clap::builder::RangedU64ValueParser;
use clap::{Parser, ValueEnum};
use frank_types::{AssistantContent, AssistantMessage, StopReason, TextContent, ToolCall, Usage};

pub const DEFAULT_HOLD_MS: u64 = 500;
pub const DEFAULT_TURNS: usize = 50;
pub const DEFAULT_USER_BYTES: usize = 1024;
pub const DEFAULT_REPLY_BYTES: usize = 65536;
pub const DEFAULT_AFTER_REPLY_BYTES: usize = 4096;
pub const DEFAULT_MODEL_PREFIX: &str = "bench";
pub const DEFAULT_STREAM_EVENT_MAX_BYTES: usize = 1 << 20;
pub const DEFAULT_CONTINUATION_PROMPT: &str = "go on from there";
pub const DEFAULT_TOOL_PARALLEL_CALLS: usize = 1;
pub const DEFAULT_ABORTED_TEXT: &str = "the configured abort text";

/// The steps of every scenario but long-transcript: 1 to 1000 agents.
const STEPS_WIDE: &[usize] = &[1, 10, 100, 1000];
/// The steps of long-transcript, whose reel holds `turns` replies per agent (about 3.3 MB per agent
/// at the default reply size), so 1000 agents would make a multi-gigabyte fixture.
const STEPS_LONG: &[usize] = &[1, 10, 100];

#[derive(Debug, Clone, Parser)]
#[command(about = "Runs N base agents in one process and prints their heap, OS and CPU numbers")]
pub struct Options {
    /// The script each agent runs.
    #[arg(long, value_enum, default_value_t = Scenario::Parked)]
    pub scenario: Scenario,
    /// Agent counts, one measured step each, in order. Default: the scenario's own steps.
    #[arg(long, value_delimiter = ',')]
    pub steps: Option<Vec<usize>>,
    /// Milliseconds: the provider's pause on each reply (in-flight) or the idle hold (parked).
    #[arg(long, default_value_t = DEFAULT_HOLD_MS)]
    pub hold_ms: u64,
    /// Prompts per agent in long-transcript.
    #[arg(long, default_value_t = DEFAULT_TURNS, value_parser = RangedU64ValueParser::<usize>::new().range(1..))]
    pub turns: usize,
    /// Bytes in each prompt.
    #[arg(long, default_value_t = DEFAULT_USER_BYTES)]
    pub user_bytes: usize,
    /// Bytes in each reply of long-transcript.
    #[arg(long, default_value_t = DEFAULT_REPLY_BYTES)]
    pub reply_bytes: usize,
    /// Bytes in the one reply of after-reply.
    #[arg(long, default_value_t = DEFAULT_AFTER_REPLY_BYTES)]
    pub after_reply_bytes: usize,
    /// Each agent's model id is this, a dash and the agent's index.
    #[arg(long, default_value = DEFAULT_MODEL_PREFIX)]
    pub model_prefix: String,
    /// The largest provider stream event the adapter accepts, in bytes.
    #[arg(long, default_value_t = DEFAULT_STREAM_EVENT_MAX_BYTES)]
    pub stream_event_max_bytes: usize,
    /// The text the loop sends when a reply ends early and the run continues.
    #[arg(long, default_value = DEFAULT_CONTINUATION_PROMPT)]
    pub continuation_prompt: String,
    /// The text an aborted run records.
    #[arg(long, default_value = DEFAULT_ABORTED_TEXT)]
    pub aborted_text: String,
    /// Tool calls one agent runs at once (its `max_parallel_calls`).
    #[arg(long, default_value_t = DEFAULT_TOOL_PARALLEL_CALLS, value_parser = RangedU64ValueParser::<usize>::new().range(1..))]
    pub tool_parallel_calls: usize,
    /// Every model call answers with an HTTP 400 error, so every agent's first turn fails. Exits
    /// non-zero: it checks that failed turns are counted.
    #[arg(long)]
    pub fail_every_call: bool,
    /// Prints, per agent life phase, the live-byte and allocation-count deltas from the counting
    /// allocator, for in-flight or tool-roundtrip. Runs the agents one after another.
    #[arg(long)]
    pub probe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scenario {
    /// Agents are built and held with no request started. Sampled before the idle hold, then held
    /// for `hold-ms` with no prompt: the RAM each idle agent holds and the CPU the idle set uses.
    Parked,
    /// One prompt per agent, sampled while every agent's request is in flight, parked in the
    /// provider's pause of `hold-ms`. Heap includes the request's own buffers.
    InFlight,
    /// One prompt per agent: a tool call, the tool's result, then a text reply. Sampled after
    /// every agent has finished.
    ToolRoundtrip,
    /// One prompt per agent answered by one `after-reply-bytes` text reply. Sampled after every
    /// agent has finished, with the reply in the transcript.
    AfterReply,
    /// `turns` prompts per agent, each answered by a `reply-bytes` text reply. Sampled after
    /// every agent has finished, with the whole transcript held.
    LongTranscript,
    /// Every agent is admitted through the child registry, as a daemon lane is, and held parked
    /// with no request started. Sampled after the last agent is admitted, then held for `hold-ms`.
    Admitted,
    /// Every agent is admitted through the child registry and then the daemon's turn limits: one
    /// prompt each, taken in waves of `max_running_turns` plus `max_queued_turns` agents, so a wave
    /// has that many turns in the system at once. Sampled while the first wave is in flight: the
    /// first `max_running_turns` requests are in the provider's pause, the next
    /// `max_queued_turns` turns wait for a slot, and the agents past the wave are built and parked.
    AdmittedInFlight,
}

impl Scenario {
    /// The steps a run takes when `--steps` is not given.
    pub fn default_steps(self) -> &'static [usize] {
        match self {
            Scenario::LongTranscript => STEPS_LONG,
            _ => STEPS_WIDE,
        }
    }

    /// Whether the step is sampled while requests are in flight.
    pub fn in_flight(self) -> bool {
        matches!(self, Scenario::InFlight | Scenario::AdmittedInFlight)
    }

    /// Whether every agent is admitted through the child registry first.
    pub fn admitted(self) -> bool {
        matches!(self, Scenario::Admitted | Scenario::AdmittedInFlight)
    }

    /// Whether each turn waits for a slot from the daemon's turn limits.
    pub fn admitted_in_flight(self) -> bool {
        self == Scenario::AdmittedInFlight
    }

    pub fn offers_tool(self) -> bool {
        self == Scenario::ToolRoundtrip
    }

    /// Prompts each agent runs. Parked agents run none.
    pub fn prompts(self, opts: &Options) -> usize {
        match self {
            Scenario::Parked | Scenario::Admitted => 0,
            Scenario::LongTranscript => opts.turns,
            _ => 1,
        }
    }

    /// The replies one agent draws, in the order its model calls take them.
    pub fn replies(self, opts: &Options) -> Vec<AssistantMessage> {
        let replies = match self {
            Scenario::Parked | Scenario::Admitted => Vec::new(),
            Scenario::InFlight | Scenario::AdmittedInFlight => {
                vec![reply(text("ok"), StopReason::Stop, None)]
            }
            Scenario::ToolRoundtrip => vec![
                reply(
                    AssistantContent::ToolCall(Box::new(ToolCall {
                        id: "call-1".into(),
                        name: crate::provider::TOOL_NAME.into(),
                        arguments: Default::default(),
                        arguments_error: None,
                        thought_signature: None,
                    })),
                    StopReason::ToolUse,
                    None,
                ),
                reply(text("done"), StopReason::Stop, None),
            ],
            Scenario::AfterReply => vec![reply(
                text(&filler(opts.after_reply_bytes)),
                StopReason::Stop,
                None,
            )],
            Scenario::LongTranscript => (0..opts.turns)
                .map(|_| reply(text(&filler(opts.reply_bytes)), StopReason::Stop, None))
                .collect(),
        };
        if opts.fail_every_call && !replies.is_empty() {
            // The scripted provider turns an `HTTP <status>: <body>` error into a provider error
            // before any event, the way a real provider rejects a request.
            return vec![reply(
                text(""),
                StopReason::Error,
                Some("HTTP 400: every call fails (--fail-every-call)".to_owned()),
            )];
        }
        replies
    }
}

/// `bytes` of letters from a fixed generator. A run of one repeated character trips the loop guard,
/// which then asks the model to go on and draws a reply the script does not have.
fn filler(bytes: usize) -> String {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..bytes)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'a' + (state % 26) as u8)
        })
        .collect()
}

fn text(text: &str) -> AssistantContent {
    AssistantContent::Text(TextContent { text: text.to_owned() })
}

fn reply(content: AssistantContent, stop_reason: StopReason, error_message: Option<String>) -> AssistantMessage {
    AssistantMessage {
        content: vec![content],
        api: "scripted".into(),
        provider: "scripted".into(),
        model: "scripted".into(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason,
        error_message,
        timestamp: 0,
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}
