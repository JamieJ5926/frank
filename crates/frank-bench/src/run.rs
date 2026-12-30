//! The runner: N agents on one `LocalSet` on one thread, each running its scenario through the
//! scripted provider. A step builds its agents, samples heap, OS and CPU numbers while they are
//! settled (in flight, parked, or finished, by scenario), then waits for them to finish.

use std::cell::{Cell, RefCell};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use frank_agent::agent::{Agent, AgentOptions, ModelRef};
use frank_types::QueueMode;
use frank_agent::hooks::Hooks;
use frank_agent::stream::StreamFn;
use frank_ai::catalog::{self, ModelRow};
use frank_ai::loop_guard::LoopGuardConfig;
use frank_ai::retry::RetryPolicy;
use frank_lanes::children::{ChildHandle, ChildRegistry};
use frank_rpc::daemon::Limits;
use frank_tool_trait::budget::Budget;
use frank_tool_trait::types::{AgentTool, ToolPolicy};
use frank_types::{AgentEvent, Message, StopReason, ThinkingLevel};
use tokio::sync::watch;
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

use crate::admission::Admission;
use crate::alloc;
use crate::config::{Options, Scenario};
use crate::measure::{self, Cpu};
use crate::provider::{Flight, NoopTool, Route};

const REPLIES_FILE_VAR: &str = "FRANK_SCRIPTED_REPLIES_FILE";
const REPLY_PAUSE_VAR: &str = "FRANK_SCRIPTED_REPLY_PAUSE_MS";
/// The seat an admitted agent's child row is bound to.
const SEAT: &str = "bench";

/// The columns `render` prints, in order. `rss_bytes` includes the scripted reel once a request has
/// read it: the provider reads the reel on its first request, so parked (no request) excludes it.
/// `reel_bytes` is the reel's size on disk.
pub const COLUMNS: &str = "n\tfinished\terrors\tlive_bytes\tpeak_bytes\tallocations\tlive_per_agent\tmarginal_per_agent\tthreads\trss_bytes\treel_bytes\ttool_calls\twall_us\tuser_us\tsys_us\tcpu_us_per_agent\tcpu_us_per_turn\thold_cpu_us";

/// One measured step. Heap bytes are relative to the heap before the step's agents were built, so a
/// negative value is a heap that shrank during the step.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    pub n: usize,
    /// Agents whose prompts all ran to the end (zero for parked).
    pub finished: usize,
    /// Agents whose turn failed: an error from the loop or a final assistant message that stopped
    /// with an error.
    pub errors: usize,
    pub live_bytes: i64,
    pub peak_bytes: i64,
    pub allocations: u64,
    pub marginal_per_agent: Option<i64>,
    pub threads: u64,
    pub rss_bytes: u64,
    pub reel_bytes: u64,
    pub tool_calls: usize,
    /// Wall time of the step: build, sample, hold and finish.
    pub wall_us: u64,
    pub user_us: u64,
    pub sys_us: u64,
    /// CPU time per prompt: the step's CPU over `n` times the prompts each agent runs. `None` for
    /// parked, which runs no prompt.
    pub cpu_us_per_turn: Option<u64>,
    /// CPU time the parked set used during its idle hold. `None` for the other scenarios.
    pub hold_cpu_us: Option<u64>,
}

impl Row {
    pub fn live_per_agent(&self) -> i64 {
        self.live_bytes / self.n as i64
    }

    pub fn cpu_us_per_agent(&self) -> u64 {
        (self.user_us + self.sys_us) / self.n as u64
    }
}

/// The failed turns across every step: what the process exit status is decided by.
pub fn failures(rows: &[Row]) -> usize {
    rows.iter().map(|row| row.errors).sum()
}

/// Runs every step after one warm-up agent. The warm-up loads the catalog rows and the scripted
/// reel before any step's baseline, so its cost is not charged to the first step.
pub fn run(opts: &Options) -> Result<Vec<Row>> {
    let steps = opts
        .steps
        .clone()
        .unwrap_or_else(|| opts.scenario.default_steps().to_vec());
    anyhow::ensure!(!steps.is_empty(), "name at least one step");
    anyhow::ensure!(steps.iter().all(|&n| n > 0), "every step names at least one agent");
    anyhow::ensure!(
        !opts.probe || matches!(opts.scenario, Scenario::InFlight | Scenario::ToolRoundtrip),
        "--probe runs the in-flight or tool-roundtrip scenario, not {:?}",
        opts.scenario
    );
    anyhow::ensure!(
        !opts.scenario.in_flight() || opts.hold_ms > 0,
        "in-flight needs --hold-ms above 0: with no pause a reply can end before the sample is taken"
    );
    let agents_total = 1 + steps.iter().sum::<usize>();
    // Dropped when `run` returns, whether the run succeeds or fails. A signal that ends the process
    // skips the drop and leaves the reel file (see `Reel`).
    let reel = Reel::write(opts, agents_total)?;
    let pause_ms = if opts.scenario.in_flight() {
        opts.hold_ms
    } else {
        0
    };
    point_provider_at(&reel.path, pause_ms)?;
    run_with_script(opts, steps, reel.bytes)
}

/// The scripted provider reads its reel path and reply pause from the environment, once, when the
/// first model call reaches it. This is the runner's only write to the environment, and it is sound
/// only while the process has one thread: a concurrent `getenv` elsewhere would race it. So the
/// write is refused unless the thread count says the process is still single-threaded.
fn point_provider_at(reel: &Path, pause_ms: u64) -> Result<()> {
    static POINTED: AtomicBool = AtomicBool::new(false);
    let threads = measure::threads()?;
    anyhow::ensure!(
        threads == 1,
        "the scripted provider's environment is set only while the process has one thread, found {threads}"
    );
    // The provider reads its reel once per process, so a second run would replay the first's script.
    anyhow::ensure!(
        !POINTED.swap(true, Ordering::SeqCst),
        "run once per process: the scripted provider reads its reel once"
    );
    // SAFETY: the thread count read above is 1, so no other thread exists to read or write the
    // environment while these two variables are set; the runtime is built after this call.
    unsafe {
        std::env::set_var(REPLIES_FILE_VAR, reel);
        std::env::set_var(REPLY_PAUSE_VAR, pause_ms.to_string());
    }
    Ok(())
}

fn run_with_script(opts: &Options, steps: Vec<usize>, reel_bytes: u64) -> Result<Vec<Row>> {
    frank_ai_scripted::install()?;
    let catalog = scripted_row()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .context("build the runtime")?;
    let local = LocalSet::new();
    let mut ctx = Ctx {
        opts: opts.clone(),
        catalog,
        next_agent: 0,
        reel_bytes,
    };
    runtime.block_on(local.run_until(async {
        if ctx.opts.probe {
            probe_steps(&mut ctx, &steps).await?;
            return Ok(Vec::new());
        }
        step(&mut ctx, 1).await?;
        let mut rows: Vec<Row> = Vec::with_capacity(steps.len());
        for n in steps {
            let mut row = step(&mut ctx, n).await?;
            row.marginal_per_agent = match rows.last() {
                None => None,
                Some(prev) => (row.live_bytes - prev.live_bytes)
                    .checked_div(n as i64 - prev.n as i64),
            };
            rows.push(row);
        }
        Ok(rows)
    }))
}

/// Everything a step needs that outlives it.
struct Ctx {
    opts: Options,
    /// The scripted provider's catalog row. Each agent gets a copy with its own model id.
    catalog: ModelRow,
    /// The model id index the next agent takes; the reel holds one entry per index.
    next_agent: usize,
    /// The reel's size on disk, which the process holds in memory once it is read.
    reel_bytes: u64,
}

/// Builds one agent's route to the provider: the endpoint the agent holds for its life, with the
/// catalog row cloned under the agent's model id. `Agent::new` takes it, so a step builds it inside
/// the sampled window.
fn build_route(
    catalog: &ModelRow,
    opts: &Options,
    flight: &Rc<watch::Sender<Flight>>,
    index: usize,
) -> Box<dyn StreamFn> {
    let mut row = catalog.clone();
    row.model.id = model_id(&opts.model_prefix, index);
    Box::new(Route {
        row,
        flight: flight.clone(),
        stream_event_max_bytes: opts.stream_event_max_bytes,
    })
}

/// The agent's own model ref: the catalog row's api and provider, and the agent's model id. The agent
/// holds it, so it is built inside the sampled window.
fn agent_model(catalog: &ModelRow, prefix: &str, index: usize) -> ModelRef {
    ModelRef {
        api: catalog.model.api.clone(),
        provider: catalog.model.provider.clone(),
        id: model_id(prefix, index),
    }
}

/// Builds one agent the way every scenario builds its agents: on its route and model from
/// `build_route`, with the scenario's options.
fn build_agent(
    opts: &Options,
    route: Box<dyn StreamFn>,
    model: ModelRef,
    tool_calls: &Rc<Cell<usize>>,
) -> Rc<Agent> {
    Rc::new(Agent::new(route, agent_options(opts, model, tool_calls)))
}

/// An agent's model id: the model prefix, a dash and the agent's index.
fn model_id(prefix: &str, index: usize) -> String {
    format!("{prefix}-{index}")
}

/// Admits one agent through the child registry, as a daemon lane is admitted: a child row under
/// its model id, bound to the seat and the model, and started.
fn admit_child(registry: &ChildRegistry, model: &str) -> ChildHandle {
    let child = registry.allocate(None, model, false);
    registry.bind(&child.id, SEAT, model);
    registry.mark_started(&child.id);
    child
}

/// Builds `n` agents and samples them once they are settled. The agents run to the end unless the
/// scenario is parked, the sample is taken, and the step returns once every agent has finished.
/// The agents are dropped when the step returns.
async fn step(ctx: &mut Ctx, n: usize) -> Result<Row> {
    let scenario = ctx.opts.scenario;
    let prompts = scenario.prompts(&ctx.opts);
    let tool_calls = Rc::new(Cell::new(0));
    let errors = Rc::new(Cell::new(0));
    let flight = Rc::new(watch::channel(Flight::default()).0);
    let finished = Rc::new(watch::channel(0).0);
    let reached = Rc::new(watch::channel(0).0);
    // Read and dropped before the step's heap window opens: only the two caps are kept.
    let (max_running, max_queued) = {
        let limits = Limits::default();
        (limits.max_running_turns, limits.max_queued_turns)
    };

    let mut indices: Vec<usize> = Vec::with_capacity(n);
    for _ in 0..n {
        indices.push(ctx.next_agent);
        ctx.next_agent += 1;
    }
    let started = Instant::now();
    let cpu_before = measure::cpu()?;
    let before = alloc::stats();
    alloc::reset_peak();
    // Built inside the window, so the registry and the admission gate count toward the step.
    let registry = scenario.admitted().then(ChildRegistry::new);
    let admission = scenario
        .admitted_in_flight()
        .then(|| Admission::new(max_running, max_queued));
    let mut children: Vec<ChildHandle> = Vec::new();
    let mut agents: Vec<Rc<Agent>> = Vec::with_capacity(n);
    // The indices are drained, not consumed: freeing their buffer inside the sampled window would
    // undercount live_bytes by its size. Each agent's route and model ref are the agent's own state,
    // so they are built here, inside the window.
    for index in indices.drain(..) {
        let route = build_route(&ctx.catalog, &ctx.opts, &flight, index);
        let model = agent_model(&ctx.catalog, &ctx.opts.model_prefix, index);
        if let Some(registry) = &registry {
            children.push(admit_child(registry, &model.id));
        }
        agents.push(build_agent(&ctx.opts, route, model, &tool_calls));
    }

    // One wave is every agent the admission gate lets into the system at once; without a gate the
    // step is one wave of all its agents.
    let wave = if admission.is_some() {
        max_running + max_queued
    } else {
        n
    };
    let mut sampled = None;
    if prompts > 0 {
        let mut spawned = 0;
        for chunk in agents.chunks(wave) {
            for agent in chunk {
                tokio::task::spawn_local(run_agent(
                    agent.clone(),
                    prompts,
                    ctx.opts.user_bytes,
                    finished.clone(),
                    errors.clone(),
                    reached.clone(),
                    admission.clone(),
                ));
            }
            spawned += chunk.len();
            if scenario.in_flight() {
                if sampled.is_none() {
                    // Every agent of the wave has asked for a slot. With the gate, only `max_running`
                    // of them reach their requests; without it, every agent's request is in flight.
                    let running = if admission.is_some() {
                        chunk.len().min(max_running)
                    } else {
                        chunk.len()
                    };
                    reached
                        .subscribe()
                        .wait_for(|count| *count >= chunk.len())
                        .await
                        .context("wait for the step's agents to ask for a slot")?;
                    // The wait ends at the first of two moments: every request of the wave has entered,
                    // or a reply has ended. A reply that ended first would be sampled as in flight, so
                    // the step fails. Nothing awaits between the wait and the sample.
                    wait_in_flight(&flight, running).await?;
                    sampled = Some((alloc::stats(), measure::sample()?));
                }
                finished
                    .subscribe()
                    .wait_for(|count| *count >= spawned)
                    .await
                    .context("wait for the step's agents to finish")?;
            }
        }
        if !scenario.in_flight() {
            finished
                .subscribe()
                .wait_for(|count| *count >= n)
                .await
                .context("wait for the step's agents to finish")?;
        }
    }
    let (now, os) = match sampled {
        Some(sample) => sample,
        None => (alloc::stats(), measure::sample()?),
    };

    let hold_cpu_us = if matches!(scenario, Scenario::Parked | Scenario::Admitted) {
        let hold_before = measure::cpu()?;
        tokio::time::sleep(Duration::from_millis(ctx.opts.hold_ms)).await;
        Some(measure::cpu()?.total_us() - hold_before.total_us())
    } else {
        None
    };

    let cpu_after = measure::cpu()?;
    let cpu = Cpu {
        user_us: cpu_after.user_us - cpu_before.user_us,
        sys_us: cpu_after.sys_us - cpu_before.sys_us,
    };
    Ok(Row {
        n,
        finished: *finished.borrow(),
        errors: errors.get(),
        live_bytes: now.live as i64 - before.live as i64,
        peak_bytes: now.peak as i64 - before.live as i64,
        allocations: (now.allocations - before.allocations) as u64,
        marginal_per_agent: None,
        threads: os.threads,
        rss_bytes: os.rss_bytes,
        reel_bytes: ctx.reel_bytes,
        tool_calls: tool_calls.get(),
        wall_us: started.elapsed().as_micros() as u64,
        user_us: cpu.user_us,
        sys_us: cpu.sys_us,
        cpu_us_per_turn: (prompts > 0).then(|| cpu.total_us() / (n * prompts) as u64),
        hold_cpu_us,
    })
}

/// Waits until `running` requests are in flight or a reply has ended. A reply that ended first
/// would be sampled as in flight, so the wait fails then.
async fn wait_in_flight(flight: &watch::Sender<Flight>, running: usize) -> Result<()> {
    let at_sample = *flight
        .subscribe()
        .wait_for(|state| state.entered >= running || state.replied > 0)
        .await
        .context("wait for the step's requests to be in flight")?;
    anyhow::ensure!(
        at_sample.replied == 0,
        "a reply ended before every request was in flight: raise --hold-ms"
    );
    Ok(())
}

async fn run_agent(
    agent: Rc<Agent>,
    prompts: usize,
    user_bytes: usize,
    finished: Rc<watch::Sender<usize>>,
    errors: Rc<Cell<usize>>,
    reached: Rc<watch::Sender<usize>>,
    admission: Option<Admission>,
) {
    reached.send_modify(|count| *count += 1);
    // Held until the agent's prompts end, so the slot is freed only when the turn is done.
    let _slot = match admission {
        None => None,
        Some(admission) => match admission.admit().await {
            Ok(slot) => Some(slot),
            Err(_) => {
                errors.set(errors.get() + 1);
                finished.send_modify(|count| *count += 1);
                return;
            }
        },
    };
    let cancel = CancellationToken::new();
    let mut emit = |_: AgentEvent| {};
    for _ in 0..prompts {
        let failed = match agent.prompt_text("u".repeat(user_bytes), &cancel, &mut emit).await {
            Err(_) => true,
            // The loop records a failed run as a final assistant message, not as an error.
            Ok(()) => agent.with_messages(last_reply_failed),
        };
        if failed {
            errors.set(errors.get() + 1);
            break;
        }
    }
    finished.send_modify(|count| *count += 1);
}

/// Whether the transcript ends with an assistant reply that stopped with an error.
fn last_reply_failed(messages: &[Message]) -> bool {
    matches!(
        messages.last(),
        Some(Message::Assistant(reply)) if reply.stop_reason == StopReason::Error
    )
}

fn agent_options(opts: &Options, model: ModelRef, tool_calls: &Rc<Cell<usize>>) -> AgentOptions {
    let tools: Vec<Box<dyn AgentTool>> = if opts.scenario.offers_tool() {
        vec![Box::new(NoopTool::new(tool_calls.clone()))]
    } else {
        Vec::new()
    };
    AgentOptions {
        model,
        system_prompt: None,
        thinking_level: ThinkingLevel::Off,
        retry: RetryPolicy::default(),
        hold_tick: None,
        loop_guard: LoopGuardConfig::default(),
        continuation_prompt: opts.continuation_prompt.clone(),
        aborted: opts.aborted_text.clone(),
        tools,
        tool_alias: None,
        tool_policy: ToolPolicy {
            max_parallel_calls: opts.tool_parallel_calls,
            ..ToolPolicy::default()
        },
        steering_mode: QueueMode::All,
        follow_up_mode: QueueMode::All,
        background_jobs: None,
        hooks: Hooks::default(),
        budget: Budget::unlimited(),
        secrets: None,
        stream_rules: Vec::new(),
    }
}

/// The scripted provider's row, from the shipped catalog and the installed providers' rows. The
/// directory is one that holds no `models.toml`, so no user rows merge in.
fn scripted_row() -> Result<ModelRow> {
    let no_user_models = std::env::temp_dir().join("frank-bench-no-user-models");
    catalog::load_merged(&no_user_models)?
        .into_iter()
        .find(|row| row.model.api == "scripted")
        .context("the scripted provider's catalog row")
}

/// The reel file: one entry per agent index, `<model-prefix>-<index>`, holding that agent's replies.
/// Each model id has its own counter, so concurrent agents cannot take each other's replies. The
/// file is created fresh (`create_new` refuses an existing path, a symlink included) and removed
/// when the guard drops. A signal that ends the process skips the drop, so the file then stays in
/// the temporary directory.
struct Reel {
    path: PathBuf,
    bytes: u64,
}

impl Reel {
    fn write(opts: &Options, agents: usize) -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("the clock is before 1970")?
            .as_nanos();
        let path = std::env::temp_dir().join(format!("frank-bench-{}-{nanos}-replies.json", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("create the reel {} (it must not exist)", path.display()))?;
        // Owned from here, so a write error below still removes the file.
        let mut reel = Reel { path, bytes: 0 };
        let mut out = BufWriter::new(file);
        out.write_all(b"{")?;
        for index in 0..agents {
            if index > 0 {
                out.write_all(b",")?;
            }
            serde_json::to_writer(&mut out, &model_id(&opts.model_prefix, index))?;
            out.write_all(b":")?;
            serde_json::to_writer(&mut out, &opts.scenario.replies(opts))?;
        }
        out.write_all(b"}")?;
        out.flush()?;
        reel.bytes = out.get_ref().metadata()?.len();
        Ok(reel)
    }
}

impl Drop for Reel {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Each agent's running state in the probe: the last sample taken of the agent in hand, and each
/// label's sums over the step's agents, in first-seen order.
struct Probe {
    prev: alloc::Stats,
    /// (label, live-byte deltas summed, allocation-count deltas summed)
    totals: Vec<(&'static str, i64, i64)>,
}

/// The labels a probe table holds: `construct`, `held`, `settled` and one per `AgentEvent` variant.
const PROBE_LABELS: usize = 32;

impl Probe {
    fn new() -> Self {
        Probe {
            prev: alloc::stats(),
            totals: Vec::with_capacity(PROBE_LABELS),
        }
    }

    /// The point before an agent's first sample.
    fn begin(&mut self) {
        self.prev = alloc::stats();
    }

    /// Adds the deltas since the previous sample to the label's sums.
    fn sample(&mut self, label: &'static str) {
        let now = alloc::stats();
        let live = now.live as i64 - self.prev.live as i64;
        let allocs = now.allocations as i64 - self.prev.allocations as i64;
        self.prev = now;
        match self.totals.iter_mut().find(|total| total.0 == label) {
            Some(total) => {
                total.1 += live;
                total.2 += allocs;
            }
            None => self.totals.push((label, live, allocs)),
        }
    }
}

/// The label of an event's sample: `event:` and the variant's name.
fn event_label(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "event:AgentStart",
        AgentEvent::AgentEnd { .. } => "event:AgentEnd",
        AgentEvent::TurnStart => "event:TurnStart",
        AgentEvent::TurnEnd { .. } => "event:TurnEnd",
        AgentEvent::RetryScheduled { .. } => "event:RetryScheduled",
        AgentEvent::RetryFinished { .. } => "event:RetryFinished",
        AgentEvent::CompactionStart => "event:CompactionStart",
        AgentEvent::Compaction { .. } => "event:Compaction",
        AgentEvent::FixedContextNote { .. } => "event:FixedContextNote",
        AgentEvent::MessageStart { .. } => "event:MessageStart",
        AgentEvent::MessageUpdate { .. } => "event:MessageUpdate",
        AgentEvent::MessageEnd { .. } => "event:MessageEnd",
        AgentEvent::RequestEnvelope { .. } => "event:RequestEnvelope",
        AgentEvent::Call { .. } => "event:Call",
        AgentEvent::CachePrefix { .. } => "event:CachePrefix",
        AgentEvent::ToolExecutionStart { .. } => "event:ToolExecutionStart",
        AgentEvent::ToolExecutionUpdate { .. } => "event:ToolExecutionUpdate",
        AgentEvent::ToolExecutionEnd { .. } => "event:ToolExecutionEnd",
        AgentEvent::BriefAmended { .. } => "event:BriefAmended",
    }
}

/// Runs each step's agents one after another, on the one `LocalSet`, and prints one table per step.
/// The first agent is a warm-up, unsampled, so the catalog and the reel's first read are not charged
/// to the first step, as in `step`.
async fn probe_steps(ctx: &mut Ctx, steps: &[usize]) -> Result<()> {
    let tool_calls = Rc::new(Cell::new(0));
    let (_, prompt_bytes) = probe_agent(ctx, &tool_calls, &Rc::new(RefCell::new(Probe::new()))).await?;
    println!(
        "sizes\tAgent\t{}\tMessage\t{}\tAgentEvent\t{}\tprompt_text_future\t{prompt_bytes}\tAssistantMessage\t{}\tContext\t{}\tRetryPolicy\t{}\tLoopGuardConfig\t{}\tToolPolicy\t{}\tHooks\t{}\tAgentLoopConfig\t{}",
        std::mem::size_of::<Agent>(),
        std::mem::size_of::<Message>(),
        std::mem::size_of::<AgentEvent>(),
        std::mem::size_of::<frank_types::AssistantMessage>(),
        std::mem::size_of::<frank_types::Context>(),
        std::mem::size_of::<frank_ai::retry::RetryPolicy>(),
        std::mem::size_of::<frank_ai::loop_guard::LoopGuardConfig>(),
        std::mem::size_of::<frank_tool_trait::types::ToolPolicy>(),
        std::mem::size_of::<frank_agent::hooks::Hooks>(),
        std::mem::size_of::<frank_agent::agent_loop::AgentLoopConfig>(),
    );
    // Every agent is kept alive until the probe ends, so `retained` counts what the agents hold.
    let mut agents: Vec<Rc<Agent>> = Vec::new();
    for &n in steps {
        let probe = Rc::new(RefCell::new(Probe::new()));
        let before = alloc::stats();
        for _ in 0..n {
            agents.push(probe_agent(ctx, &tool_calls, &probe).await?.0);
        }
        let end = alloc::stats();
        print_table(n, &probe.borrow(), before, end);
    }
    Ok(())
}

/// One probe agent, sampled at each phase: `construct` once built, `held` once its request is in
/// flight, `settled` once its prompt has finished, and `event:<variant>` for every event between.
/// Returns the agent for the caller to keep alive, and the size of its prompt future.
async fn probe_agent(
    ctx: &mut Ctx,
    tool_calls: &Rc<Cell<usize>>,
    probe: &Rc<RefCell<Probe>>,
) -> Result<(Rc<Agent>, usize)> {
    let flight = Rc::new(watch::channel(Flight::default()).0);
    probe.borrow_mut().begin();
    let index = ctx.next_agent;
    ctx.next_agent += 1;
    let route = build_route(&ctx.catalog, &ctx.opts, &flight, index);
    let model = agent_model(&ctx.catalog, &ctx.opts.model_prefix, index);
    let agent = build_agent(&ctx.opts, route, model, tool_calls);
    probe.borrow_mut().sample("construct");
    let task_agent = agent.clone();
    let task_probe = probe.clone();
    let user_bytes = ctx.opts.user_bytes;
    let prompt = async move {
        let cancel = CancellationToken::new();
        let mut emit = move |event: AgentEvent| task_probe.borrow_mut().sample(event_label(&event));
        task_agent.prompt_text("u".repeat(user_bytes), &cancel, &mut emit).await
    };
    let prompt_bytes = std::mem::size_of_val(&prompt);
    let task = tokio::task::spawn_local(prompt);
    probe.borrow_mut().sample("spawned");
    flight
        .subscribe()
        .wait_for(|state| state.entered >= 1)
        .await
        .context("wait for the probe's request to be in flight")?;
    probe.borrow_mut().sample("held");
    task.await.context("join the probe's prompt")??;
    // A failed run ends as an assistant error reply, not as an error: the probe refuses it, as run_agent counts it.
    anyhow::ensure!(
        !agent.with_messages(last_reply_failed),
        "a probed turn ended with an error reply"
    );
    probe.borrow_mut().sample("settled");
    Ok((agent, prompt_bytes))
}

/// One step's table: the header, a row per label with its sums over `n`, then `retained`: the live
/// bytes and allocations between the step's first agent and the end, over `n`.
fn print_table(n: usize, probe: &Probe, before: alloc::Stats, end: alloc::Stats) {
    let per = n as i64;
    println!("n\tlabel\tlive_bytes_per_agent\tallocs_per_agent");
    for (label, live, allocs) in &probe.totals {
        println!("{n}\t{label}\t{}\t{}", live / per, allocs / per);
    }
    let live = end.live as i64 - before.live as i64;
    let allocs = end.allocations as i64 - before.allocations as i64;
    println!("{n}\tretained\t{}\t{}", live / per, allocs / per);
}

/// The rows as tab-separated lines under `COLUMNS`. The first step has no earlier step to take a
/// marginal against, and the columns that a scenario does not measure print `-`.
pub fn render(rows: &[Row]) -> String {
    let mut out = format!("{COLUMNS}\n");
    for row in rows {
        let marginal = row
            .marginal_per_agent
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let per_turn = row
            .cpu_us_per_turn
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let hold = row
            .hold_cpu_us
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            row.n,
            row.finished,
            row.errors,
            row.live_bytes,
            row.peak_bytes,
            row.allocations,
            row.live_per_agent(),
            marginal,
            row.threads,
            row.rss_bytes,
            row.reel_bytes,
            row.tool_calls,
            row.wall_us,
            row.user_us,
            row.sys_us,
            row.cpu_us_per_agent(),
            per_turn,
            hold,
        ));
    }
    out
}
