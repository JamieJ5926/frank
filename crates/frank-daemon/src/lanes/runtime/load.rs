use super::*;
use frank_proc::process_table::CpuWindow;

/// One lane's process groups at one process-table read. The compile fields hold cargo, rustc and every
/// process they started; the others hold the rest.
#[derive(Clone, Copy, Default)]
pub(super) struct Load {
    pub(super) cpu: f32,
    pub(super) rss_kib: u64,
    pub(super) secs: f64,
    pub(super) compile_rss_kib: u64,
    pub(super) compile_secs: f64,
}

/// The daemon's own CPU, the lanes' summed CPU and, when `per_lane` is set (`lanes.laneCpuCapPercent`
/// above 0), each lane's processes' CPU seconds, read time and process groups, from one read of the process
/// table. The CPU percents are the use since `window`'s previous read, the time since the previous
/// sample (about `lanes.cpuSampleSecs`); the flag is false on the first read, whose percents must
/// not be used. Runs on a blocking thread from `spawn_cpu_sample`, never the caller's.
fn cpu_reading(compile: &[String], per_lane: bool, window: &mut CpuWindow) -> (CpuRead, bool) {
    let mut table = frank_proc::process_table::process_table();
    let measured = window.measure(&mut table);
    let me = std::process::id() as i32;
    let daemon = table
        .iter()
        .find(|entry| entry.pid == me)
        .map_or(0.0, |entry| entry.cpu_percent);
    let owners = frank_proc::process_groups::group_owners();
    let loads = lane_loads(&owners, &table, compile);
    let lanes_sum = loads.values().map(|load| load.cpu).sum();
    let mut lanes_by_id: BTreeMap<String, LaneCpu> = BTreeMap::new();
    if per_lane {
        for entry in &table {
            let Some(lane) = owners.get(&entry.pgid) else {
                continue;
            };
            let lane = lanes_by_id.entry(lane.clone()).or_default();
            lane.cpu_secs.insert(entry.pid, entry.cpu_secs);
            if entry.read_secs > lane.read_secs {
                lane.read_secs = entry.read_secs;
            }
        }
        for (pgid, lane) in &owners {
            lanes_by_id
                .entry(lane.clone())
                .or_default()
                .pgids
                .push(*pgid);
        }
    }
    let read = CpuRead {
        daemon,
        lanes_sum,
        lanes: lanes_by_id,
    };
    (read, measured)
}

/// The last process-table read and when it was taken. Every CPU read goes through
/// [`process_table_cached`], so the reads share one walk per poll interval.
pub(super) type ProcTable = Arc<
    Mutex<
        Option<(
            std::time::Instant,
            Arc<Vec<frank_proc::process_table::ProcEntry>>,
        )>,
    >,
>;

/// The process table, reused while the last read is younger than `poll_secs`. A zero poll interval
/// reuses nothing, since no elapsed time is below zero. The lock is held across the read, so
/// concurrent readers share one walk.
pub(super) fn process_table_cached(
    cache: &ProcTable,
    poll_secs: u64,
) -> Arc<Vec<frank_proc::process_table::ProcEntry>> {
    let mut last = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, table)) = last.as_ref()
        && at.elapsed() < Duration::from_secs(poll_secs)
    {
        return Arc::clone(table);
    }
    let table = Arc::new(frank_proc::process_table::process_table());
    *last = Some((std::time::Instant::now(), Arc::clone(&table)));
    table
}

/// Per lane, the CPU percent, resident KiB and CPU seconds of its process groups, from one
/// process-table read, with the processes of `compile` commands and their descendants kept
/// apart. A group no lane owns contributes nothing.
pub(super) fn lane_loads(
    owners: &BTreeMap<i32, String>,
    table: &[frank_proc::process_table::ProcEntry],
    compile: &[String],
) -> BTreeMap<String, Load> {
    struct Proc {
        ppid: i32,
        pgid: i32,
        cpu: f32,
        rss_kib: u64,
        secs: f64,
        is_compile: bool,
    }
    let mut procs: HashMap<i32, Proc> = HashMap::new();
    for entry in table {
        let is_compile = compile.contains(&entry.comm);
        procs.insert(
            entry.pid,
            Proc {
                ppid: entry.ppid,
                pgid: entry.pgid,
                cpu: entry.cpu_percent,
                rss_kib: entry.rss_kib,
                secs: entry.cpu_secs,
                is_compile,
            },
        );
    }
    let mut loads: BTreeMap<String, Load> = BTreeMap::new();
    for proc in procs.values() {
        let Some(lane) = owners.get(&proc.pgid) else {
            continue;
        };
        // Walk up the parents: a process under a compile command is compile work. The walk stops
        // at pid 0 (the kernel task, whose own ppid is 0) like at a missing pid, and is bounded by
        // the table size so any other pid cycle cannot loop it.
        let mut compiling = proc.is_compile;
        let mut at = proc.ppid;
        for _ in 0..procs.len() {
            if compiling || at <= 0 {
                break;
            }
            let Some(parent) = procs.get(&at) else {
                break;
            };
            compiling = parent.is_compile;
            at = parent.ppid;
        }
        let load = loads.entry(lane.clone()).or_default();
        if compiling {
            load.compile_rss_kib += proc.rss_kib;
            load.compile_secs += proc.secs;
        } else {
            load.cpu += proc.cpu;
            load.rss_kib += proc.rss_kib;
            load.secs += proc.secs;
        }
    }
    loads
}

impl LaneRuntime {
    /// `lanes.cpuBudgetPercent` and `lanes.laneCpuCapPercent` as the generation the seat refresh keeps
    /// (`daemon.seatRefreshMs`) reads them, so an edit counts without a reload. A settings file that
    /// does not load leaves the last values that did.
    fn live_cpu_limits(&self) -> (u32, u32) {
        let generation = self
            .held_generation()
            .unwrap_or_else(|| self.cached_held_generation());
        let lanes = generation.settings().get::<LanesSettings>();
        (lanes.cpu_budget_percent, lanes.lane_cpu_cap_percent)
    }

    /// Read the CPU sample every `lanes.cpuSampleSecs`, off the daemon thread, and keep the latest
    /// completed reading in `cpu_sample` for admission, applying `lanes.laneCpuCapPercent` when it is
    /// above 0. The CPU figures are the use since the previous sample, about `lanes.cpuSampleSecs`, so
    /// admission gets its first one after one interval. Both limits are read again at each interval.
    /// While both are 0 the process table is not read, the last reading is dropped and no lane stays
    /// stopped.
    pub fn spawn_cpu_sample(self: &Rc<Self>) {
        let start = self.settings.get::<LanesSettings>();
        let every = Duration::from_secs(start.cpu_sample_secs.max(1));
        let compile = Arc::new(start.compile_commands.clone());
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("load_cpu_sample", async move {
            let mut window = CpuWindow::default();
            loop {
                let (budget, cap) = runtime.live_cpu_limits();
                if budget == 0 && cap == 0 {
                    window = CpuWindow::default();
                    runtime.cpu_sample.set(None);
                    runtime.release_all_throttles();
                    tokio::time::sleep(every).await;
                    continue;
                }
                let mut owned = std::mem::take(&mut window);
                let compile = Arc::clone(&compile);
                let sample = tokio::task::spawn_blocking(move || {
                    let (reading, measured) = cpu_reading(&compile, cap > 0, &mut owned);
                    (reading, measured, owned)
                });
                if let Ok((reading, measured, returned)) = sample.await {
                    window = returned;
                    if measured {
                        runtime
                            .cpu_sample
                            .set(Some((reading.daemon, reading.lanes_sum)));
                    }
                    if cap > 0 {
                        runtime.apply_cpu_throttle(cap, &reading);
                    } else {
                        runtime.release_all_throttles();
                    }
                }
                tokio::time::sleep(every).await;
            }
        });
    }
}
