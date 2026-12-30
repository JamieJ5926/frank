#![allow(unused_crate_dependencies)]
//! Measures what one `Agent` prompt allocates as the transcript grows: 50 prompts of 1 KiB text,
//! each answered by a 64 KiB reply. Prints the bytes allocated per turn, the peak live heap, the
//! transcript length, and whether turn 50 allocated less than one reply more than turn 2.
//!
//! The example counts heap bytes with a global allocator that wraps `System` and tracks live and
//! peak bytes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use anyhow::Result;
use frank_agent::agent::{Agent, AgentOptions, ModelRef};
use frank_types::QueueMode;
use frank_agent::hooks::Hooks;
use frank_agent::stream::StreamFn;
use frank_ai::loop_guard::LoopGuardConfig;
use frank_ai::retry::RetryPolicy;
use frank_tool_trait::budget::Budget;
use frank_tool_trait::types::{BoxFuture, ToolPolicy};
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, AssistantMessageEvent, Context, Ledger,
    StopReason, TextContent, ThinkingLevel, Usage,
};
use tokio_util::sync::CancellationToken;

const TURNS: usize = 50;
const USER_BYTES: usize = 1024;
const REPLY_BYTES: usize = 65536;

struct Counter;

static TOTAL: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            TOTAL.fetch_add(layout.size(), Relaxed);
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counter = Counter;

struct Echo {
    reply: AssistantMessage,
}

impl StreamFn for Echo {
    fn stream<'a>(
        &'a self,
        _context: &'a Context,
        _level: ThinkingLevel,
        _cancel: &'a CancellationToken,
        _ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(async move {
            on_event(AssistantMessageEvent::Start {
                partial: self.reply.clone(),
            });
            Ok(self.reply.clone())
        })
    }
}

fn main() {
    let reply = AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: "x".repeat(REPLY_BYTES),
        })],
        api: "test".into(),
        provider: "test".into(),
        model: "test".into(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: 0,
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    };
    let agent = Agent::new(
        Box::new(Echo { reply }),
        AgentOptions {
            model: ModelRef {
                api: "test".into(),
                provider: "test".into(),
                id: "test".into(),
            },
            system_prompt: None,
            thinking_level: ThinkingLevel::Off,
            retry: RetryPolicy::default(),
            hold_tick: None,
            loop_guard: LoopGuardConfig::default(),
            continuation_prompt: "go on from there".to_owned(),
            aborted: "the configured abort text".to_owned(),
            tools: Vec::new(),
            tool_alias: None,
            tool_policy: ToolPolicy {
                max_parallel_calls: 1,
                ..ToolPolicy::default()
            },
            steering_mode: QueueMode::All,
            follow_up_mode: QueueMode::All,
            background_jobs: None,
            hooks: Hooks::default(),
            budget: Budget::unlimited(),
            secrets: None,
            stream_rules: Vec::new(),
        },
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build the runtime");
    let cancel = CancellationToken::new();
    let text = "u".repeat(USER_BYTES);
    let mut per_turn = Vec::with_capacity(TURNS);
    for _ in 0..TURNS {
        let before = TOTAL.load(Relaxed);
        runtime
            .block_on(agent.prompt_text(text.clone(), &cancel, &mut |_: AgentEvent| {}))
            .expect("the run finishes");
        per_turn.push(TOTAL.load(Relaxed) - before);
    }
    for (turn, bytes) in per_turn.iter().enumerate() {
        println!("turn {} alloc_bytes {bytes}", turn + 1);
    }
    let growth = per_turn[TURNS - 1] as i64 - per_turn[1] as i64;
    println!("peak_live_bytes {}", PEAK.load(Relaxed));
    println!("transcript_messages {}", agent.state().messages.len());
    println!(
        "growth_below_one_reply {}",
        if growth < REPLY_BYTES as i64 {
            "yes"
        } else {
            "no"
        }
    );
}
