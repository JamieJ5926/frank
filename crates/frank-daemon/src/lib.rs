//! The daemon: one always-running process that owns sessions, lanes and extension processes, and
//! answers one client wire. It listens on one socket, keeps one `Registry` of sessions, and
//! answers `Hello`, `Status`, `Stop`, `Open`, `Attach`, `Prompt`, `Steer`, `Cancel`, `Sessions`
//! and `Rpc`.
//!
//! It runs on a current-thread tokio runtime with a `LocalSet`, because
//! `frank_runtime::runtime::Chat` holds `Rc` and `RefCell` and cannot cross threads. One process,
//! one thread, no thread per session is the efficiency choice for the whole daemon program.
//!
//! Source: old Frank `crates/frank_daemon/src/server.rs` (674 lines) and `main.rs` at b134a9536;
//! reshaped to the v2 `frank_rpc` wire and to flags passed by the spawner rather than a settings
//! load.

pub mod activation;
mod admission;
mod approvals;
pub mod archive_loop;
mod store_caps;
mod backup_loop;
pub(crate) mod binary_fingerprint;
pub mod boards;
mod build_slots;
mod daemon_args;
pub mod descriptor;
pub mod devices;
pub mod feed; pub mod feed_queue;
mod child_reaper;
mod group_reaper;
mod exec_lock;
mod git_gc;
mod heap_release;
mod home_gone;
mod idle_compact;
mod idle_evict;
mod inbox;
mod inbox_panel;
mod keep_awake;
pub mod lane_workspace;
pub mod lanes;
pub mod log;
mod machine_guard;
mod notify;
mod panel_reads;
mod panel_task;
mod ssh_polls;
pub mod orch;
mod peers_forward;
mod perms;
mod playbooks;
mod ps;
pub mod registry;
pub use self_reload::take_exec_carry;
pub use frank_proc::exec_helper::init as init_exec_helper;
mod refill_feed;
mod relay_listen;
mod run_cwd;
mod schedule;
mod scratch_sweep;
pub(crate) mod self_reload;
mod server;
mod server_idle;
mod server_steer;
mod signal_drain;
mod signal_note;
mod slow_step;
mod spill_sweep;
pub mod stall_sample;
mod steer;
mod transport;
mod unclean_exit;

use std::cell::{Cell, RefCell};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, Wake, Waker};
use std::time::{Duration, Instant};

use anyhow::Context as _;

use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::{LanesSettings, RefillSource};
use frank_settings::relay::RelaySettings;
use frank_settings::remote::MachinesSettings;
use frank_rpc::transport::{TcpTransport, Transport, UnixTransport};
use frank_panel_wire::{PanelState, PoolVerdict, PoolView};
use lanes::LaneRuntime;
use tokio::sync::watch;
use tokio::task::{JoinHandle, LocalSet};
use transport::UnixSocketListener;

pub use activation::Activation;
use devices::DevicePoller;
pub use frank_rpc::daemon::{ActivationRecord, DaemonPaths, FileLock, Limits, StateWord, build_id};
use frank_rpc::daemon::{TokenFile, paused};
use peers_forward::{Forwards, policy as forward_policy};
use relay_listen::RelayListeners;
use frank_runtime::relay::RelayServer;
pub use registry::{Registry, Settled};
pub use signal_drain::handover_list_missing;

const USAGE: &str = "usage: frank-daemon [--version] --dir DIR --agent-dir DIR --cwd DIR \
[--drain-secs N] [--idle-exit-secs N] [--max-running-turns N] [--max-queued-turns N] \
[--session-idle-evict-secs N] [--session-retention-days N] [--roots-file NAME] [--token-file NAME] [--log-max-bytes N] \
[--panel-sample-ms N] \
[--device-poll-ms N] [--process-poll-secs N] [--devices HOST,...] [--ssh-timeout-ms N] [--ssh-connect-timeout-secs N] \
[--ssh-stderr-bytes N] \
[--nvidia-smi CMD] [--machine-name NAME] [--gate-slots N --gate-slot-dir DIR] [--safe] [--last-good]";

/// The least time between two lane target sweeps of a running daemon.
const LANE_TARGET_SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// The daemon's own state: the listener, the paths, the activation state, the drain flag and the sessions it holds.
pub struct Daemon {
    paths: DaemonPaths,
    listener: UnixSocketListener,
    /// The `daemon.listen` listener, when that setting names an address.
    tcp: Option<transport::TcpSocketListener>,
    /// File name inside the daemon directory this process mints (`--token-file`, else `daemon.tokenFile`).
    token_file: String,
    activation: Activation,
    started: Instant,
    /// Process start time in ms since the UNIX epoch: distinguishes a same-pid re-exec from the daemon it had.
    started_unix_ms: u64,
    /// Fired by `Op::Stop`; the drain driver reads it beside the stop signals, so a wire stop
    /// drains exactly as SIGTERM does.
    drain_asked: tokio::sync::Notify,
    /// Fired by `Op::Handover`; the same driver reads it, and it ends the daemon at once with the
    /// lanes left `Running` instead of draining them.
    handover_asked: tokio::sync::Notify,
    /// Fired by the first feed subscriber, so the serve loop arms its panel and device ticks.
    feed_joined: tokio::sync::Notify,
    draining: Cell<bool>,
    connections: Cell<usize>,
    /// TCP connections open now, counted against `max_connections`. A Unix socket connection is not.
    tcp_open: Cell<usize>,
    /// `daemon.maxConnections`: the most TCP connections open at once. 0 is no limit.
    max_connections: usize,
    /// `daemon.helloTimeoutSecs`: how long a TCP connection may take to send its hello. 0 is no limit.
    hello_timeout: Duration,
    /// `daemon.writeTimeoutSecs`: how long one write to a TCP client may stall before the connection closes. `None` is no limit.
    write_timeout: Option<Duration>,
    /// `daemon.maxFailedHellos`: failed hellos a TCP connection may make before the daemon closes it. 0 is no limit.
    max_failed_hellos: u64,
    /// `daemon.subscriberQueueDepth`: messages a session subscriber may have queued. 0 is no limit.
    subscriber_queue_depth: usize,
    last_activity: Cell<Instant>,
    stop: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    registry: Rc<Registry>,
    /// The newest panel document. Each connection that asked for the feed (`Op::Subscribe`) holds
    /// a receiver on it, so the receiver count is the subscriber count.
    feed: feed::Published,
    /// The patches the feed's subscribers share, so windows that hold the same document pair get one patch.
    patches: Arc<feed::PatchShared>,
    /// The sessions the feed follows, and the handle that queues changes of its document.
    panel: RefCell<feed::Source>,
    /// Carries an edit of the daemon's settings files to the process-wide values.
    process_settings: Arc<panel_reads::ProcessSettings>,
    /// The panel document's fleet files as last parsed.
    fleet: Arc<std::sync::Mutex<feed::fleet::Cache>>,
    /// The local machine and each `[machines]` row, sampled for the document's `machine` and `devices` sections.
    devices: RefCell<DevicePoller>,
    /// Connections that asked for the process list (`Subscribe.process_list`). The device poll
    /// walks the table only while this is not zero. A chat feed subscription does not increment it.
    process_list: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// One ssh forward supervisor per configured machine.
    forwards: Forwards,
    /// One relay listener per machine whose row sets `relaySocket`.
    relay_listeners: RelayListeners,
    lanes: Rc<LaneRuntime>,
    /// The one group reap allowed to be in flight. `group_reaper::reap` walks the groups directory,
    /// removes records and signals groups, so it runs on a blocking thread, and the idle tick
    /// starts none while this still holds an unfinished task.
    group_reap: RefCell<Option<JoinHandle<usize>>>,
    /// The one inbox expiry allowed to be in flight. `inbox::tick` spawns it, so an inbox write does
    /// not hold the serve loop, and starts none while this still holds an unfinished task.
    inbox_expiry: RefCell<Option<JoinHandle<()>>>,
    /// The locks a clean exit releases before its notifier waits. See [`ExitLocks`].
    exit_locks: RefCell<Option<ExitLocks>>,
    /// The hold that keeps the machine awake while lanes run.
    keep_awake: RefCell<keep_awake::KeepAwake>,
    /// `daemon.drainSecs` (`limits.drain_secs`): how long an explicit reload waits for admitted work.
    drain_cap: Duration,
    /// `daemon.reloadReadySecs`: the deadline the exec'd image's pending record carries.
    reload_ready_secs: u64,
    /// Where the change note reads its landed units, from `update::note_source_from_settings`.
    reload_note: Option<frank_update::update::NoteSource>,
    /// Set while an explicit reload waits for its drain, so a second reload is refused.
    reload_waiting: Cell<bool>,
    /// `--agent-dir` and `--cwd` as this daemon was started with: the identity its reload's argv carries.
    agent_dir: PathBuf,
    start_cwd: PathBuf,
    /// The path this process started from, read once at start. An install renames a new file over it, and then
    /// `current_exe()` names the unlinked file on Linux, so the watch and the explicit reload both use this path.
    binary: PathBuf,
    /// The settings watch the seat tick runs: hand edits recorded at each reload, `user` notices delivered.
    settings_watch: Arc<lanes::settings_watch::Watch>,
}

/// The locks a daemon holds for its whole life. A clean exit drops them before the notifier waits,
/// so a client that starts a daemon during the notice gets a fresh one.
struct ExitLocks {
    _lifetime: FileLock,
    _machine_guard: Option<machine_guard::MachineGuard>,
}

/// What a [`Daemon`] is built from. The listener is bound last, after every load that can fail.
struct DaemonParts<'a> {
    paths: DaemonPaths,
    listener: UnixSocketListener,
    tcp: Option<transport::TcpSocketListener>,
    max_connections: usize,
    hello_timeout: Duration,
    write_timeout: Option<Duration>,
    max_failed_hellos: u64,
    subscriber_queue_depth: usize,
    token_file: String,
    activation: Activation,
    registry: Rc<Registry>,
    forwards: Forwards,
    relay_listeners: RelayListeners,
    lanes: Rc<LaneRuntime>,
    setup: Arc<frank_runtime::runtime::setup::Setup>,
    devices: &'a frank_rpc::daemon::DeviceConfig,
    idle_carry: Duration,
    exit_locks: ExitLocks,
    keep_awake: keep_awake::KeepAwake,
    drain_cap: Duration,
    reload_ready_secs: u64,
    reload_note: Option<frank_update::update::NoteSource>,
    agent_dir: PathBuf,
    start_cwd: PathBuf,
    binary: PathBuf,
}

impl Daemon {
    /// The socket is a 0600 file only this user can open, so every connection accepted on it is
    /// trusted and none is gated.
    fn new(parts: DaemonParts<'_>) -> Rc<Self> {
        let glyph_settings = parts.setup.global_only.settings.clone();
        let (stop, stop_rx) = watch::channel(false);
        Rc::new(Self {
            paths: parts.paths,
            listener: parts.listener,
            tcp: parts.tcp,
            token_file: parts.token_file,
            activation: parts.activation,
            started: Instant::now(),
            started_unix_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
            drain_asked: tokio::sync::Notify::new(),
            handover_asked: tokio::sync::Notify::new(),
            feed_joined: tokio::sync::Notify::new(),
            draining: Cell::new(false),
            connections: Cell::new(0),
            tcp_open: Cell::new(0),
            max_connections: parts.max_connections,
            hello_timeout: parts.hello_timeout,
            write_timeout: parts.write_timeout,
            max_failed_hellos: parts.max_failed_hellos,
            subscriber_queue_depth: parts.subscriber_queue_depth,
            last_activity: Cell::new(
                Instant::now()
                    .checked_sub(parts.idle_carry)
                    .unwrap_or_else(Instant::now),
            ),
            stop,
            stop_rx,
            registry: parts.registry,
            feed: watch::channel(None).0,
            patches: Arc::new(feed::PatchShared::new()),
            process_settings: Arc::new(panel_reads::ProcessSettings::new(Arc::clone(&parts.setup))),
            fleet: Arc::default(),
            panel: RefCell::new(
                feed::Source::new(parts.subscriber_queue_depth)
                    .with_host(frank_runtime::loaded::Host::new(parts.setup))
                    .with_settings(glyph_settings),
            ),
            devices: RefCell::new(DevicePoller::new(
                parts.devices,
                parts.lanes.ssh_polls.clone(),
            )),
            process_list: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            forwards: parts.forwards,
            relay_listeners: parts.relay_listeners,
            lanes: parts.lanes,
            group_reap: RefCell::new(None),
            inbox_expiry: RefCell::new(None),
            exit_locks: RefCell::new(Some(parts.exit_locks)),
            keep_awake: RefCell::new(parts.keep_awake),
            drain_cap: parts.drain_cap,
            reload_ready_secs: parts.reload_ready_secs,
            reload_note: parts.reload_note,
            reload_waiting: Cell::new(false),
            settings_watch: Arc::new(lanes::settings_watch::Watch::new(&parts.agent_dir)),
            agent_dir: parts.agent_dir,
            start_cwd: parts.start_cwd,
            binary: parts.binary,
        })
    }

    /// Drops the lifetime lock and the machine guard. A clean exit calls this before its notifier
    /// waits.
    pub(crate) fn release_exit_locks(&self) {
        drop(self.exit_locks.borrow_mut().take());
    }

    /// Register a feed subscriber and hand back the stream its connection reads documents from,
    /// as patches when `patches` is set, with inbox changes as rows when `inbox_rows` is, and with the reply text of only the `viewed` lanes when it names them, the other lanes carrying the end of theirs, `reply_chars` long, when that is not 0. The subscriber ends with the stream: the connection drops
    /// it when it closes, on every path. The first subscriber takes a fresh sample, because the
    /// daemon samples only while a panel is attached and the document last published predates
    /// everything since then.
    pub async fn subscribe(
        &self,
        patches: bool,
        inbox_rows: bool,
        process_list: bool,
        viewed: Option<std::collections::BTreeSet<String>>,
        reply_chars: usize,
    ) -> feed::FeedStream {
        let hold = process_list.then(|| {
            self.process_list
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::sync::Arc::clone(&self.process_list)
        });
        let first = self.feed_subscribers() == 0;
        let stream = feed::FeedStream::new(
            &self.feed,
            Arc::clone(&self.patches),
            patches,
            inbox_rows,
            viewed,
            reply_chars,
            hold,
        );
        if first {
            self.feed_joined.notify_one();
            self.publish_panel().await;
        }
        stream
    }

    /// True while a subscriber asked for the machine process list.
    pub fn process_list_wanted(&self) -> bool {
        self.process_list.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    /// How many side panels hold a process-list subscription: `frank panel`, the `frank-panel` page and a
    /// chat whose docked column draws Devices (docs/panel.md, Publishing).
    pub fn panel_clients(&self) -> usize {
        self.process_list.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many panel processes are subscribed. The feed samples only while this is not zero.
    pub fn feed_subscribers(&self) -> usize {
        self.feed.receiver_count()
    }

    /// Release every session the feed follows once the last panel is gone, so no turn's events are
    /// retained for a channel nothing drains.
    fn release_feed_if_unattached(&self) {
        if self.feed_subscribers() == 0 {
            self.panel.borrow_mut().follow(&self.registry, false);
        }
    }

    /// Take in finished device polls and start each source that is due. `at` is the tick's own
    /// scheduled instant, so a source polled on one tick is due on the next: the poll's start time
    /// is then never later than the tick that started it.
    fn poll_devices(&self, at: Instant) {
        self.devices
            .borrow_mut()
            .poll(at, self.process_list_wanted());
    }

    /// The Agents figure of the local device row: the sessions held in memory plus the lanes that
    /// are running.
    fn agents(&self) -> u32 {
        let sessions = self.registry.loaded_entries().len();
        u32::try_from(sessions + self.lanes.lanes_in_flight()).unwrap_or(u32::MAX)
    }

    /// Applies an edit of the daemon's settings files on a blocking thread, for a wire op that
    /// answers with lane rows.
    pub(crate) async fn apply_settings_edits(&self) {
        let settings = Arc::clone(&self.process_settings);
        if crate::lanes::runtime::on_own_thread("frank-settings-edit", move || settings.apply_edits())
            .await
            .is_none()
        {
            eprintln!("frank-daemon: settings check did not finish");
        }
    }

    /// Subscribe the panel fold to every held session before a turn emits, while a panel is
    /// attached. A tick that subscribes after `retry_scheduled` has already been broadcast never
    /// sees that event. With no panel attached nothing is followed, so no event is retained.
    pub fn follow_panel(&self) {
        self.panel
            .borrow_mut()
            .follow(&self.registry, self.feed_subscribers() > 0);
    }

    /// Follow the sessions, fold what they sent and publish the document, which reaches every
    /// subscriber only when it differs from the last one handed out. An idle daemon therefore
    /// sends nothing, and a change it has no other way to hear about reaches the panel within one
    /// `panel.sampleMs` tick.
    ///
    /// The tick is not the only caller: the first `Subscribe` and an idle eviction publish here at
    /// once. An `Open`, an `Attach` and the end of a connection do not: this thread serves every
    /// request, and a publish folds the whole lane roster, so one run inline would hold the
    /// client's next request until it finished. Their changes reach the panel on the next tick.
    /// With no panel attached nothing is folded, so an idle daemon with no panel costs no work at
    /// all. A device poll that finished since the last tick is taken in here, so a reading reaches
    /// the document within one tick of landing.
    ///
    /// This thread only captures the inputs. The `frank-panel-writer` thread builds the document,
    /// drops an unchanged one and sends it ([`feed::Source::publish`]); this returns after that send.
    pub async fn publish_panel(&self) {
        if self.feed_subscribers() == 0 {
            return;
        }
        let (devices, machine) = {
            let mut poller = self.devices.borrow_mut();
            poller.drain();
            (poller.document(Some(self.agents())), poller.machine())
        };
        let disk =
            panel_reads::read_off_thread(&self.lanes, &self.process_settings, &self.fleet).await;
        // The build-slot records the disk read just took serve the lane rows too.
        let slots = crate::lanes::activity::Slots {
            holds: disk.holds,
            tickets: disk.tickets,
        };
        let lanes = self
            .lanes
            .panel_lanes(
                &crate::lanes::agent_tree::sessions(&self.registry),
                &slots,
                &disk.delivered,
            )
            .await;
        let build_queue = feed::build_queue(&slots.tickets, &slots.holds, &lanes);
        let mut panel = self.panel.borrow_mut();
        // The await above yields, so the last panel may have gone meanwhile: follow by the live count.
        panel.follow(&self.registry, self.feed_subscribers() > 0);
        let waiting = feed_queue::waiting_items(
            &self.registry,
            &self.lanes.admission_waits(),
            &slots.tickets,
        );
        let irc = self.lanes.irc_traffic();
        // The counts every surface shows, from one tally: the panel's lanes, every project and machine.
        let count = frank_rpc::running::of_infos(lanes.iter().map(|lane| lane.as_ref()));
        let (finished_today, failed_today) = self.lanes.orch().today_counts();
        let pool = PoolView {
            running: count.total(),
            waiting: count.waiting,
            verdict: self.lanes.refill_verdict().borrow().as_ref().map(
                |verdict| match verdict {
                    Ok(()) => PoolVerdict::Go,
                    Err(reason) => PoolVerdict::Hold {
                        reason: reason.clone(),
                    },
                },
            ),
            tally: Some(frank_rpc::running::to_wire(count, finished_today, failed_today)),
        };
        use feed::TickFill;
        let activities = feed::background_activities(&slots.holds, &disk.gate_locks);
        // The settings and the index the lanes runtime reads, as its own spend read does.
        let usage = {
            let generation = self.lanes.generation();
            let panel = generation
                .settings()
                .get::<frank_settings::panel::PanelSettings>();
            panel.usage_tokens.then(|| feed::UsageRead {
                location: generation.setup.index_location(),
                window_days: panel.usage_window_days,
                rows: panel.usage_token_rows,
                refresh: Duration::from_millis(panel.usage_token_refresh_ms),
                agent_dir: generation.setup.agent_dir.clone(),
                auth_dir: generation.setup.global_only.settings.auth_dir.clone(),
            })
        };
        panel.drain();
        let mut running_jobs = self.lanes.job_summaries();
        running_jobs.extend(self.registry.held_unordered().iter().flat_map(|entry| entry.job_summaries()));
        running_jobs.retain(|job| job.running);
        // Oldest first, so the rows keep their places from one tick to the next.
        running_jobs.sort_by_key(|job| job.started);
        let sent = panel.publish(
            &self.registry,
            lanes,
            devices,
            machine,
            TickFill {
                waiting,
                irc,
                activities,
                usage, build_queue,
                fleet: feed::fleet::Inputs {
                    files: disk.fleet,
                    schedules: self.lanes.schedules().panel_views(),
                },
                asks: Vec::new(),
                running_jobs,
            },
            pool,
            self.panel_clients(),
            self.feed.clone(),
        );
        drop(panel);
        // An error is a job that panicked, which the writer has already reported.
        let _ = sent.await;
    }
}

/// The document the feed sends, with the lane pool the daemon reports for this tick.
fn with_pool(document: &PanelState, pool: &PoolView, panel_clients: usize) -> Arc<PanelState> {
    let mut document = document.clone();
    document.pool = Some(pool.clone());
    document.panel_clients = panel_clients;
    Arc::new(document)
}

impl Daemon {
    /// A persistent accept error, such as a descriptor limit, must not spin the loop.
    async fn accept_backoff(error: io::Error) {
        eprintln!("frank-daemon: accept failed: {error}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Accept one connection on the daemon's own listener. The owned handle lets a `select!` arm
    /// await it while the loop body still uses the daemon.
    async fn accept_one(daemon: Rc<Daemon>) -> io::Result<UnixTransport> {
        daemon.listener.accept().await
    }

    /// Accept one connection on the TCP listener, or never resolve when `daemon.listen` is empty.
    async fn accept_tcp(daemon: Rc<Daemon>) -> io::Result<TcpTransport> {
        match &daemon.tcp {
            Some(listener) => listener.accept().await,
            None => std::future::pending().await,
        }
    }

    /// The host token a remote hello must present: the file this process was started with
    /// (`limits.token_file`, which `--token-file` overrides), read now, so a rotation reaches the
    /// next connection. Empty when no usable file exists, which no token matches.
    pub(crate) fn host_token(&self) -> String {
        TokenFile::new(self.paths.dir(), &self.token_file)
            .read()
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Serve one accepted connection, unless the daemon is draining: a draining daemon answers
    /// every new connection with an error and closes it, so a reconnecting client fails at once
    /// instead of waiting in the backlog until the daemon exits.
    async fn admit<T: Transport + 'static>(daemon: &Rc<Daemon>, stream: T) {
        let tcp = !stream.local_socket();
        let refusal = if daemon.is_draining() {
            Some("the daemon is draining and refuses new connections")
        } else if tcp
            && daemon.max_connections > 0
            && daemon.tcp_open.get() >= daemon.max_connections
        {
            Some("too many connections")
        } else {
            None
        };
        if let Some(message) = refusal {
            let mut notice = stream;
            let error = server::wire_error(None, None, message);
            let _ = server::send(&mut notice, &error).await;
            return;
        }
        if tcp {
            daemon.tcp_open.set(daemon.tcp_open.get() + 1);
        }
        daemon.connection_opened();
        let connection = Rc::clone(daemon);
        slow_step::spawn_named("serve_connection", async move {
            server::handle(connection, stream).await;
        });
    }

    /// Whether the lanes run on another daemon (`daemon.lanesDir` set), so this daemon runs none of
    /// the lane-scaled work (the pool, refill, schedules, lane resume and peer forwards).
    fn lanes_elsewhere(&self) -> bool {
        self.lanes.settings().get::<DaemonSettings>().lanes_elsewhere()
    }

    pub fn status(&self) -> frank_rpc::protocol::DaemonStatus {
        frank_rpc::protocol::DaemonStatus {
            pid: std::process::id(),
            build: build_id().sha.to_string(),
            uptime_secs: self.started.elapsed().as_secs(),
            started_unix_ms: self.started_unix_ms,
            socket: self.paths.socket(),
            sessions: self.registry.held_count(),
            process_limit: frank_agent::open_files::soft_process_limit().unwrap_or(0),
            forwards: self.forwards.rows(),
            daily_spend: lanes::refill::daily_spend_view(&self.lanes),
            refill: (!self.lanes_elsewhere()).then(|| self.lanes.refill_switch().on()),
            seats: self.lanes.seat_names(),
            approval_mode: self.lanes.placed_settings(),
            anthropic_accounts: self.lanes.anthropic_accounts(),
            account_usage: self.lanes.account_usage(),
            forecast: self.lanes.forecast(),
            missing_tools: missing_tools(&self.lanes, &self.agent_dir),
        }
    }

    /// `frank awake`: force the hold on or off, or report it, with the turns and lanes in flight.
    pub fn awake(
        &self,
        action: frank_rpc::commands::awake::AwakeAction,
    ) -> frank_rpc::protocol::AwakeState {
        self.keep_awake.borrow_mut().act(action, self.in_flight())
    }

    /// The turns and lanes in flight, as the count the keep-awake hold reads.
    fn in_flight(&self) -> u32 {
        u32::try_from(self.registry.in_flight()).unwrap_or(u32::MAX)
    }

    pub fn paths(&self) -> &DaemonPaths {
        &self.paths
    }

    /// One idle tick's group reap: await the reap an earlier tick started once it has finished, then
    /// start another unless one is still running. Only the two paths move into the closure, so no `Rc`
    /// crosses to the blocking thread. Completion is recorded by this awaiter rather than by the closure's
    /// last statement, so a panic inside `reap` logs and frees the slot instead of leaving it occupied forever.
    async fn reap_groups(&self) {
        let done = self
            .group_reap
            .borrow()
            .as_ref()
            .is_some_and(|task| task.is_finished());
        let finished = if done {
            self.group_reap.borrow_mut().take()
        } else {
            None
        };
        if let Some(task) = finished
            && let Err(error) = task.await
        {
            eprintln!("frank-daemon: group reap failed: {error}");
        }
        group_reaper::reap_exec_children();
        let mut slot = self.group_reap.borrow_mut();
        if slot.is_none() {
            let groups = self.paths.groups();
            let jobs = [self.paths.jobs(), self.paths.session_jobs()];
            *slot = Some(tokio::task::spawn_blocking(move || {
                let killed = group_reaper::reap(&groups, &jobs);
                child_reaper::reap_settled_leaders(&jobs);
                killed
            }));
        }
    }

    /// The sessions this daemon holds.
    pub fn registry(&self) -> &Rc<Registry> {
        &self.registry
    }

    /// The lane runtime the daemon's sessions and wire ops share.
    pub fn lanes(&self) -> &Rc<LaneRuntime> {
        &self.lanes
    }

    /// Ask for the same drain a first SIGTERM starts. The permit is kept, so a request that lands
    /// before the driver waits is not lost.
    pub fn ask_drain(&self) {
        self.drain_asked.notify_one();
    }

    /// Resolves when a wire stop has asked for the drain.
    pub async fn drain_requested(&self) {
        self.drain_asked.notified().await;
    }

    /// Ask for a handover: the daemon refuses new turns and lanes, then exits at once with every
    /// running lane left `Running`, so the daemon that starts next continues each one from its
    /// transcript. The permit is kept, as [`Daemon::ask_drain`] keeps it, so a request that lands
    /// before the driver waits is not lost.
    pub fn ask_handover(&self) {
        self.handover_asked.notify_one();
    }

    /// Resolves when a wire handover has asked for the daemon to hand its lanes over and exit.
    pub async fn handover_requested(&self) {
        self.handover_asked.notified().await;
    }

    /// True when nothing the daemon owes is running or waiting: its turns and its lanes. The
    /// drain and the idle exit both read this rather than a second flag that could disagree with
    /// the sessions and the lane tree.
    pub fn turns_settled(&self) -> bool {
        self.registry.in_flight() == 0
    }

    /// Nothing the idle tick's fast path serves is pending: no turn or lane in flight, no queued
    /// refill, no schedule holding the daemon, no owed wake and no lane retro waiting for its collect
    /// window or running. The idle tick then waits for the heartbeat instead of `daemon.idleTickMs`,
    /// and the idle exit waits for the same state.
    fn idle_quiet(&self) -> bool {
        self.turns_settled() && !self.lanes.stale_batch_pending() && !self.lanes.refill_has_ready()
            && !self.lanes.schedules().holds_daemon()
            && !inbox::holds_daemon()
            && !self.registry.owes_wake()
            && !self.registry.any_compacting()
            && !self.registry.asks_due()
            && !crate::orch::retro_pending()
    }

    /// Whether the idle arm needs the short `daemon.idleTickMs` period: the daemon is not quiet, or
    /// the arm has work of its own that waits on that tick: a keep-awake hold to reconcile, an open
    /// inbox item to expire, roots still opening for the inbox tick, or the pause marker.
    fn idle_needs_short_tick(&self) -> bool {
        !self.idle_quiet()
            || self.registry.asks_due()
            || self.keep_awake.borrow().needs_tick()
            || frank_lanes::inbox::shared().has_open()
            || !self.registry.roots_are_open()
            || paused(self.paths().dir())
            || self.registry.held_unordered().iter().any(|entry| {
                entry.chat().is_some_and(|chat| {
                    chat.compaction_settings()
                        .is_ok_and(|settings| settings.idle_secs > 0)
                })
            })
    }

    /// The drain flag. A first stop signal sets it, and the accept loop stops admitting new
    /// connections from then on.
    pub fn begin_drain(&self) {
        self.draining.set(true);
    }

    /// True once a drain has begun. A draining daemon admits no new connection.
    fn is_draining(&self) -> bool {
        self.draining.get()
    }

    /// Ask the accept loop to end. The daemon exits after the loop's socket is removed.
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    pub fn stop_notify(&self) -> watch::Receiver<bool> {
        self.stop_rx.clone()
    }

    pub fn activation(&self) -> &Activation {
        &self.activation
    }

    fn connection_opened(&self) {
        self.connections.set(self.connections.get() + 1);
        self.last_activity.set(Instant::now());
    }

    pub(crate) fn connection_closed(&self) {
        self.connections
            .set(self.connections.get().saturating_sub(1));
        self.last_activity.set(Instant::now());
        self.release_feed_if_unattached();
    }

    /// A TCP connection that `admit` counted has ended.
    pub(crate) fn tcp_closed(&self) {
        self.tcp_open.set(self.tcp_open.get().saturating_sub(1));
    }

    pub(crate) fn subscriber_queue_depth(&self) -> usize {
        self.subscriber_queue_depth
    }

    pub(crate) fn hello_timeout(&self) -> Duration {
        self.hello_timeout
    }

    pub(crate) fn write_timeout(&self) -> Option<Duration> {
        self.write_timeout
    }

    pub(crate) fn max_failed_hellos(&self) -> u64 {
        self.max_failed_hellos
    }

    fn idle_for(&self) -> Duration {
        if self.connections.get() > 0 {
            Duration::ZERO
        } else {
            self.last_activity.get().elapsed()
        }
    }
}

/// What the arguments ask for: the daemon to run.
struct Start {
    paths: DaemonPaths,
    limits: Limits,
    agent_dir: PathBuf,
    cwd: PathBuf,
    floor: Option<bool>,
}

/// Parse the daemon's arguments and run it, and write the `exiting` line for every way that ends
/// other than a stop, which `signal_drain` names when the stop arrives: bad arguments, a fatal
/// error, a panic that unwinds out of the run, a lost race for the lock. `main` is a thin call into
/// this.
pub fn run_from_args(args: &[String]) -> ExitCode {
    log::install_panic_hook();
    let start = match daemon_args::parse_args(args) {
        Ok(Some(start)) => start,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            log::exiting(&format!("bad arguments: {message}"));
            return ExitCode::from(2);
        }
    };
    // Before any settings or path read: the environment may name another daemon's folder.
    if let Err(err) = frank_config::app::set_daemon_agent_dir(start.agent_dir.clone()) {
        log::exiting(&format!("bad agent directory: {err}"));
        return ExitCode::from(2);
    }
    let paths = start.paths.clone();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(
            start.paths,
            start.limits,
            start.agent_dir,
            start.cwd,
            start.floor,
        )
    }));
    // The run's registries are dropped, so their files are queued; this waits for the removals.
    frank_tools::jobs::flush_journals();
    // A fatal error or a panic skips the serve tail, so descriptor saves may still be queued.
    descriptor::flush_descriptor_writer();
    match ran {
        Ok(Ok(code)) => code,
        Ok(Err(error)) => {
            let reason = format!("fatal error: {error:#}");
            Activation::close_if_open(&paths, &reason);
            log::exiting(&reason);
            frank_daemon_control::exit_history::record_crash(&paths, &reason);
            ExitCode::from(2)
        }
        Err(payload) => {
            let reason = format!("panic: {}", log::panic_message(&*payload));
            Activation::close_if_open(&paths, &reason);
            log::exiting(&reason);
            frank_daemon_control::exit_history::record_crash(&paths, &reason);
            ExitCode::from(101)
        }
    }
}

/// The status reply's missing tools, looked up with the bin dir the lane settings resolve to.
fn missing_tools(lanes: &LaneRuntime, agent_dir: &Path) -> Vec<String> {
    frank_rpc::protocol::DaemonStatus::missing_tools(
        frank_update::update::install_dirs(lanes.settings(), agent_dir)
            .ok()
            .map(|dirs| dirs.bin_dir)
            .as_deref(),
    )
}

/// The lane runtime's config: loaded once here, from the working directory and agent dir the
/// spawner passed, so the lanes read the same settings the daemon's sessions do.
fn load_lanes(
    paths: &DaemonPaths,
    agent_dir: &Path,
    cwd: PathBuf,
    stamp: frank_runtime::generation::InputStamp,
    generation: &frank_runtime::generation::Generation,
) -> anyhow::Result<Rc<LaneRuntime>> {
    lane_workspace::retire::set_keep_lane_ids(
        generation.settings().get::<LanesSettings>().keep_lane_ids.clone(),
    );
    lane_workspace::retire::set_kept_dir(agent_dir.join("data").join("lanes-kept"));
    LaneRuntime::load(
        generation,
        stamp,
        paths.dir(),
        &paths.jobs(),
        agent_dir,
        &cwd,
    )
}

/// Run one daemon until it stops. Returns the process exit code: 0 for a stop, a drain that
/// settled, or a race this process lost; an `Err` is a fatal error the caller logs.
pub fn run(
    paths: DaemonPaths,
    limits: Limits,
    agent_dir: PathBuf,
    cwd: PathBuf,
    floor: Option<bool>,
) -> anyhow::Result<ExitCode> {
    frank_runtime::profile_resume::set_binary(build_id().sha);
    #[cfg(target_os = "macos")]
    raise_loop_thread_qos();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build the tokio runtime")?;
    let local = LocalSet::new();
    let serving = Box::pin(serve(paths, limits, agent_dir, cwd, floor));
    runtime.block_on(local.run_until(on_own_wake(serving)))
}

/// Raises the calling thread, which runs the loop, to the user-initiated class (priority 37, not 31):
/// at 31 it waits behind nice-0 build processes. A probe on macOS showed that `pthread_create` threads
/// and child processes (fork+exec, `posix_spawn`) do not inherit the class, so blocking-pool threads,
/// tools, lanes and builds stay at 31.
#[cfg(target_os = "macos")]
fn raise_loop_thread_qos() {
    // SAFETY: the call changes only the calling thread's scheduling class and takes no pointer.
    let rc = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
    };
    if rc != 0 {
        log::line(&format!(
            "frank-daemon: could not raise the loop thread's scheduling class: {}",
            io::Error::from_raw_os_error(rc)
        ));
    }
}

/// A future's own waker: whether it was woken, and the waker of the task that polls it.
struct OwnWake {
    woken: AtomicBool,
    outer: Mutex<Option<Waker>>,
}

impl Wake for OwnWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        if let Some(outer) = self
            .outer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            outer.wake_by_ref();
        }
    }
}

/// Polls `future` only when its own waker fired. `LocalSet::run_until` polls its future before every
/// batch of local tasks, so a bare serve loop would run its whole `select!` on each lane's wake.
fn on_own_wake<F: std::future::Future>(
    mut future: Pin<Box<F>>,
) -> impl std::future::Future<Output = F::Output> {
    let own = Arc::new(OwnWake {
        woken: AtomicBool::new(true),
        outer: Mutex::new(None),
    });
    let waker = Waker::from(Arc::clone(&own));
    std::future::poll_fn(move |cx| {
        // Store the outer waker before reading the flag: a wake after the read then finds it, so none is lost.
        match &mut *own.outer.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(outer) => outer.clone_from(cx.waker()),
            empty => *empty = Some(cx.waker().clone()),
        }
        if !own.woken.swap(false, Ordering::AcqRel) {
            return Poll::Pending;
        }
        future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
    })
}

/// The lifetime lock this start takes. An exec keeps the pid, and the pending record its predecessor
/// wrote names this pid with the reload deadline. The predecessor dropped the lock when it exec'd, so
/// a lock still held now is a client's momentary probe (`lock_held`): such a start polls for the holder
/// until that deadline instead of exiting `another daemon already serves`. Any other start takes the lock once.
fn take_lifetime_lock(paths: &DaemonPaths) -> io::Result<FileLock> {
    let exec_deadline = Activation::open_record(paths)
        .filter(|record| record.pid == std::process::id() && record.state == StateWord::Pending)
        .and_then(|record| record.ready_by_ms);
    loop {
        match FileLock::try_exclusive(&paths.lock()) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && exec_deadline.is_some_and(|by| frank_types::now_ms() < by) =>
            {
                std::thread::sleep(exec_lock::EXEC_LOCK_POLL);
            }
            other => return other,
        }
    }
}

async fn serve(
    paths: DaemonPaths,
    limits: Limits,
    agent_dir: PathBuf,
    cwd: PathBuf,
    floor: Option<bool>,
) -> anyhow::Result<ExitCode> {
    let binary = std::env::current_exe().context("find the daemon's own binary")?;
    // Before any settings read: a safe daemon reads no settings file, and its restart resumes no lane.
    if let Some(last_good) = floor {
        let chosen = frank_settings::safe::Floor::choose(last_good, &agent_dir)?;
        let line = chosen.line();
        frank_settings::safe::engage(chosen);
        eprintln!("frank-daemon: {line}; no lane resumes at start");
    }
    // First, so a stop signal that lands while the daemon is still starting is held and drained on
    // once the driver runs; until a handler exists it would end the process with no line.
    let stops = signal_drain::take_stop_signals();
    // Before any child exists, because every session starts a few sidecars and the daemon holds two
    // or three pipes for each of them: the limit inherited from the shell is what runs out first.
    let open_files = match frank_agent::open_files::raise_soft_limit() {
        Ok(raised) => format!("{} -> {}", raised.before, raised.after),
        Err(error) => format!("unraised, {error}"),
    };
    // Raised to the hard limit before settings load, so a child started during load inherits it.
    // `daemon.processLimit` is applied once settings are in, and may lower this. The ready line
    // prints the limit inherited at start, not the intermediate hard limit.
    let inherited_processes = frank_agent::open_files::raise_process_limit()
        .ok()
        .map(|raised| raised.before);
    if let Err(message) = frank_update::update::ensure_installed_binary(
        "start the daemon",
        build_id().sha,
        "frank-daemon",
        &agent_dir,
    ) {
        eprintln!("frank-daemon: {message}");
        return Ok(ExitCode::FAILURE);
    }
    paths
        .ensure_dir()
        .with_context(|| format!("create the daemon directory {}", paths.dir().display()))?;
    frank_proc::process_groups::record_groups_in(paths.groups());
    let lifetime = match take_lifetime_lock(&paths) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            log::exiting(&format!(
                "another daemon already serves {}",
                paths.dir().display()
            ));
            return Ok(ExitCode::SUCCESS);
        }
        Err(error) => {
            return Err(anyhow::Error::from(error)
                .context(format!("take the lock {}", paths.lock().display())));
        }
    };
    // A reload hands its change note to this image through `<daemon.dir>/change-note`. A note
    // naming this build is a reload to announce: keep it until the reattached chats have had
    // their reattach window, then clear it. Any other note is stale, and a fresh start removes
    // it so a later restart reports nothing.
    let build = build_id();
    let own_sha = build.sha.strip_suffix("-dirty").unwrap_or(build.sha);
    let note_kept = frank_update::update::read_change_note(paths.dir())
        .filter(|line| frank_update::update::note_target_sha(line) == Some(own_sha));
    if note_kept.is_none() {
        let _ = frank_update::update::clear_change_note(paths.dir());
    }

    // An exec keeps the pid, so its own pending record is its predecessor's exit, already logged.
    let own_pid = std::process::id();
    let started_ms = chrono::Utc::now().timestamp_millis();
    let record = frank_rpc::daemon::read_record(&paths).filter(|r| r.pid != own_pid);
    let open_record = Activation::open_record(&paths).filter(|r| {
        r.pid != own_pid && !unclean_exit::exit_logged(&paths.log(), r.pid, r.heartbeat_ms)
    });
    let previous = unclean_exit::previous_end(
        &paths.log(),
        open_record.as_ref().and_then(|r| r.heartbeat_ms),
        started_ms,
        record.as_ref().map(|r| r.pid),
    );
    let unclean_text = if let Some(open) = open_record {
        let report = unclean_exit::diagnostic_report_for(open.pid, open.heartbeat_ms);
        let cause = unclean_exit::unclean_cause(
            &open,
            unclean_exit::boot_time_ms(),
            previous.after_exit.as_ref(),
            report.as_ref(),
        );
        Some(format!(
            "frank-daemon: unclean exit: the previous daemon, pid {} build {}, left activation {:?} with no exit logged: {cause}",
            open.pid, open.build, open.state,
        ))
    } else if let Some(unclean_exit::ExitRecord {
        pid,
        signal: Some(signal),
        asked: false,
    }) = previous.exit.filter(|exit| exit.pid != own_pid)
    {
        let build = record
            .as_ref()
            .filter(|r| r.pid == pid)
            .map_or("unknown", |r| r.build.as_str());
        Some(format!(
            "frank-daemon: the previous daemon, pid {pid} build {build}, exited on {}",
            unclean_exit::clean_cause(&signal),
        ))
    } else {
        None
    };
    if let Some(text) = &unclean_text {
        eprintln!("{text}");
    }
    let journals = [paths.jobs(), paths.session_jobs()];
    let orphans = group_reaper::reap(&paths.groups(), &journals);
    if orphans > 0 {
        eprintln!(
            "frank-daemon: killed {orphans} process groups left running by a dead owner"
        );
    }

    let activation = Activation::new(paths.clone(), build_id().sha);
    activation
        .mark_pending()
        .with_context(|| format!("write {}", paths.activation().display()))?;

    // The same loads the reload check runs (`load_start_in`), so a settings file that refuses a reload is one that
    // stops this start. The process-wide effects follow the load, as `Setup::load_in` applies them.
    let loaded =
        frank_runtime::generation::load_start_in(cwd.clone()).and_then(|(stamp, generation)| {
            frank_runtime::runtime::setup::Setup::apply_process_settings(&generation.setup);
            generation.setup.finish_start()?;
            Ok((stamp, generation))
        });
    let (stamp, generation) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            let message = format!(
                "load lane runtime under {}: {error:#}",
                paths.dir().display()
            );
            activation.mark_failed(&message);
            return Err(anyhow::anyhow!(message));
        }
    };
    let setup = Arc::clone(&generation.setup);
    let daemon_settings = setup.global_only.settings.get::<DaemonSettings>();
    let cap = (daemon_settings.process_limit > 0).then_some(daemon_settings.process_limit);
    let processes = match frank_agent::open_files::apply_process_limit(cap) {
        Ok(raised) => format!(
            "{} -> {}",
            inherited_processes.unwrap_or(raised.before),
            raised.after
        ),
        Err(error) => format!("unraised, {error}"),
    };
    if let Some(text) = &unclean_text {
        notify::send(&setup.global_only.settings, text);
    }
    let machine_guard = if daemon_settings.machine_guard
        && !frank_settings::daemon::is_scratch(&agent_dir)
    {
        let file = Path::new(&daemon_settings.machine_guard_file);
        match machine_guard::take(file, &agent_dir) {
            Ok(Ok(guard)) => Some(guard),
            Ok(Err(holder)) => {
                let text = machine_guard::refusal(file, &holder);
                activation.mark_failed(&text);
                log::exiting(&text);
                eprintln!("frank-daemon: {text}");
                return Ok(ExitCode::FAILURE);
            }
            Err(error) => {
                let message = format!("take the machine guard {}: {error}", file.display());
                activation.mark_failed(&message);
                return Err(anyhow::anyhow!(message));
            }
        }
    } else {
        None
    };

    let exit_locks = ExitLocks {
        _lifetime: lifetime,
        _machine_guard: machine_guard,
    };

    // The daemon's own files are owner-only, and the token exists from the first start, so `frank host
    // token` never mints a second file behind a running daemon.
    if let Err(error) = perms::harden_start_files(paths.dir(), &limits.token_file) {
        let message = format!("{error}");
        activation.mark_failed(&message);
        log::exiting(&message);
        eprintln!("frank-daemon: {message}");
        return Ok(ExitCode::FAILURE);
    }

    let lanes = match load_lanes(&paths, &agent_dir, cwd.clone(), stamp, &generation) {
        Ok(loaded) => loaded,
        Err(error) => {
            let message = format!(
                "load lane runtime under {}: {error:#}",
                paths.dir().display()
            );
            activation.mark_failed(&message);
            return Err(anyhow::anyhow!(message));
        }
    };
    // This only starts the missing-tools probe thread; nothing waits for it. Until it ends a status
    // reply names `TOOLS_UNPROBED`, never an empty list.
    missing_tools(&lanes, &agent_dir);
    if let Err(error) =
        frank_lanes::board::shared().attach(Arc::new(boards::BoardFiles::new(paths.dir())))
    {
        let message = format!("load the boards under {}: {error}", paths.dir().display());
        activation.mark_failed(&message);
        return Err(anyhow::anyhow!(message));
    }
    if let Err(why) = inbox::attach(
        &paths,
        setup
            .global_only
            .settings
            .get::<frank_settings::inbox::InboxSettings>(),
        setup.app.text_table.tools.ask.clone(),
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .notify_timeout_secs,
    )
    .await
    {
        eprintln!("frank-daemon: inbox off: {why}");
    }
    let join_grace_secs = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .join_grace_secs;
    let abort_grace = Duration::from_millis(
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .abort_grace_ms,
    );
    let registry = match Registry::open(&paths, &limits, Rc::clone(&lanes)) {
        Ok(registry) => Rc::new(registry),
        Err(error) => {
            let message = format!(
                "read daemon state under {}: {error:#}",
                paths.dir().display()
            );
            activation.mark_failed(&message);
            return Err(anyhow::anyhow!(message));
        }
    };
    lanes.set_sessions(Rc::downgrade(&registry));

    let bound = match self_reload::exec_listen_fd() {
        Some(fd) => {
            // SAFETY: `fd` is the listener the previous image of this pid kept open across its exec
            // (`keep_open_for_exec`, handed over as `FRANK_DAEMON_LISTEN_FD` read in `self_reload`), and
            // this image is its only owner: nothing else in this process takes it.
            unsafe { transport::UnixSocketListener::adopt(&paths.socket(), fd) }
        }
        None => transport::UnixSocketListener::bind(&paths.socket()).await,
    };
    let listener = match bound {
        Ok(listener) => listener,
        Err(error) => {
            let message = format!("bind {}: {error}", paths.socket().display());
            activation.mark_failed(&message);
            return Err(anyhow::anyhow!(message));
        }
    };
    let listen = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .listen
        .trim()
        .to_owned();
    let max_connections = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .max_connections;
    let hello_timeout = Duration::from_secs(
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .hello_timeout_secs,
    );
    let write_timeout = Some(Duration::from_secs(
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .write_timeout_secs,
    ))
    .filter(|limit| !limit.is_zero());
    let max_failed_hellos = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .max_failed_hellos;
    let subscriber_queue_depth = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .subscriber_queue_depth;
    let tcp = if listen.is_empty() {
        None
    } else {
        match transport::TcpSocketListener::bind(&listen).await {
            Ok(tcp) => Some(tcp),
            Err(error) => {
                listener.remove_socket();
                let message = format!("bind daemon.listen {listen}: {error}");
                activation.mark_failed(&message);
                return Err(anyhow::anyhow!(message));
            }
        }
    };
    if let Err(error) = activation.mark_ready() {
        listener.remove_socket();
        return Err(
            anyhow::Error::from(error).context(format!("write {}", paths.activation().display()))
        );
    }
    // Lease the generation this daemon runs from, so an install's prune keeps it while this pid
    // lives: a later reload execs from it. Best effort — a daemon not running from the installed
    // prefix leases nothing, and a failure warns rather than failing a ready daemon.
    if let Err(error) = frank_update::update::lease_running_generation() {
        eprintln!("frank-daemon: warning: lease the running generation: {error:#}");
    }

    // A daemon started for one lane (its `--dir` under `lanes/<lane…>/`) exists only for that lane's own test: it
    // never forwards to a peer machine, because a tunnel keeps a connection open and `idle_for` then counts the
    // daemon as busy forever, so it could never exit on idle (proved on 2026-12-09 by pids 74943 and 84543).
    // With `daemon.lanesDir` set this is the root daemon: the lane daemon owns the peer forwards, the pool,
    // the refill, the schedules and the lane resume (docs/daemon.md, Two daemons).
    // A scratch daemon never opens a reverse forward: it replaces the socket file on the peer and leaves it
    // dead when it stops.
    let lanes_elsewhere = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .lanes_elsewhere();
    let relay_carry = self_reload::exec_relay_carry();
    let forwards = if frank_settings::daemon::is_lane_scoped(paths.dir()) || lanes_elsewhere {
        // This daemon owns no reverse forwards: close any carried leases so their ssh groups end
        // through the lease watcher instead of surviving as orphans.
        for item in &relay_carry.forwards {
            drop(crate::transport::owned_inherited_fd(item.lease_fd));
            drop(crate::transport::owned_inherited_fd(item.stderr_fd));
        }
        Forwards::off()
    } else {
        Forwards::start(
            paths.dir(),
            &setup.global_only.settings.get::<MachinesSettings>().list(),
            &forward_policy(&setup.global_only.settings),
            !(frank_settings::daemon::is_scratch(paths.dir())
                || frank_settings::daemon::is_scratch(&agent_dir)),
            relay_carry.forwards,
        )
    };
    let mirrors = Rc::clone(&lanes);
    let live = Rc::clone(&lanes);
    let relay_listeners = relay_listen::RelayListeners::start(
        paths.dir(),
        &setup.global_only.settings.get::<MachinesSettings>().list(),
        Rc::new(RelayServer::new(
            agent_dir.clone(),
            Box::new(move || {
                live.held_generation().context("relay has no live generation")
            }),
            Box::new(move |machine, peer_lane| mirrors.mirror_lane_of(machine, peer_lane)),
        )),
        setup
            .global_only
            .settings
            .get::<RelaySettings>()
            .relay_max_in_flight,
        relay_carry.listeners,
    );

    lanes.spawn_usage_poll(&setup);
    lanes.spawn_balance_poll(&setup);
    lanes.spawn_balancer();
    lanes.spawn_daily_spend_refresh();
    lanes.spawn_cpu_sample();
    archive_loop::start(Arc::clone(&setup), binary.clone(), agent_dir.clone(), paths.log());
    store_caps::start(Arc::clone(&setup));
    // daemon.gitGcSecs schedules git gc on the daemon's --cwd.
    git_gc::start(Arc::clone(&setup), &agent_dir, cwd.clone());
    spill_sweep::start(Arc::clone(&setup));
    backup_loop::start(Arc::clone(&setup));
    let feed = setup.global_only.settings.get::<LanesSettings>();
    let (feed_secs, feed_command, feed_sources, feed_timeout) = (
        feed.refill_feed_secs,
        feed.refill_feed_command.clone(),
        RefillSource::join(&feed.refill_source, ","),
        feed.refill_feed_timeout_secs,
    );
    let resume_text = setup.app.text_table.common.clone();
    let scratch_sweep = setup
        .global_only
        .settings
        .get::<LanesSettings>()
        .scratch_sweep
        .clone();
    let agent_dir_env = setup.app.agent_dir_env.clone();
    let reload_poll = setup.global_only.settings.reload().poll;
    // With reloadBinary on, the daemon's own reload takes a ready newer build at once; the
    // daemon.reloadMinIntervalSecs throttle applies only while reloadBinary is off (default).
    let reload_min_interval = if setup.global_only.settings.reload().enabled {
        Duration::ZERO
    } else {
        Duration::from_secs(
            setup
                .global_only
                .settings
                .get::<DaemonSettings>()
                .reload_min_interval_secs,
        )
    };
    let reload_install = setup
        .global_only
        .settings
        .get::<frank_settings::update::UpdateSettings>()
        .install;
    let reload_ready_secs = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .reload_ready_secs;
    let idle_tick = Duration::from_millis(
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .idle_tick_ms
            .max(1),
    );
    let update_note =
        frank_update::update::note_source_from_settings(&setup.global_only.settings, &agent_dir);
    let note_wait = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .reattach_wait();
    if note_kept.is_some() {
        let dir = paths.dir().to_path_buf();
        slow_step::spawn_named("serve_clear_change_note", async move {
            tokio::time::sleep(note_wait).await;
            let _ = frank_update::update::clear_change_note(&dir);
        });
    }
    let keep_awake = keep_awake::KeepAwake::new(
        &setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .keep_awake,
        std::process::id(),
    );
    let daemon = Daemon::new(DaemonParts {
        paths: paths.clone(),
        listener,
        tcp,
        max_connections,
        hello_timeout,
        write_timeout,
        max_failed_hellos,
        subscriber_queue_depth,
        token_file: limits.token_file.clone(),
        activation,
        registry,
        forwards,
        relay_listeners,
        lanes,
        setup,
        devices: &limits.devices,
        idle_carry: self_reload::exec_carry(),
        exit_locks,
        keep_awake,
        drain_cap: Duration::from_secs(limits.drain_secs),
        reload_ready_secs,
        reload_note: update_note,
        agent_dir: agent_dir.clone(),
        start_cwd: cwd.clone(),
        binary,
    });
    eprintln!(
        "frank-daemon: ready pid {} build {} socket {} ({} sessions) open files {open_files} processes {processes}",
        std::process::id(),
        build_id().sha,
        daemon.paths().socket().display(),
        daemon.registry().held_count()
    );

    // The root daemon of a split (`daemon.lanesDir` set) runs none of the lane-scaled work below: the
    // lane daemon resumes lanes, fires schedules, tops up the pool and runs the sweeps.
    let lanes_elsewhere = daemon.lanes_elsewhere();
    if !lanes_elsewhere {
        if let Err(error) = lanes::refill::warm_daily_spend(daemon.lanes()) {
            eprintln!("frank-daemon: daily spend: {error:#}");
        }
        daemon.lanes().reattach_remote();
        daemon
            .lanes()
            .resume_or_settle_after_restart(daemon.paths().dir());
        schedule::start(daemon.lanes());
        daemon.lanes().start_retire_timer();
        scratch_sweep::start(
            &scratch_sweep,
            &cwd,
            &agent_dir,
            &agent_dir_env,
            std::time::Duration::from_secs(u64::from(feed_timeout)),
        );
        refill_feed::start(
            feed_secs,
            &feed_command,
            &feed_sources,
            feed_timeout,
            &cwd,
            &agent_dir,
            &agent_dir_env,
        );
    }
    // After the lane startup above: a completed parent held for its running child is restored
    // to `live` by `resume_or_settle_after_restart`, so it must not be judged dead before then.
    inbox::reconcile_dead_lanes(&daemon).await;
    daemon.registry().mark_crashed_turns();
    daemon.registry().discard_unresumed_session_journals();
    daemon.registry().resume_cut_turns(&resume_text);
    daemon.registry().resume_owed_children();
    let signal_argv_max = daemon.lanes().settings().get::<DaemonSettings>().signal_sender_argv_max_chars;
    signal_drain::install(Rc::clone(&daemon), stops, limits.drain_secs, join_grace_secs, abort_grace, signal_argv_max);
    self_reload::spawn(
        Rc::clone(&daemon),
        reload_poll,
        reload_min_interval,
        reload_install,
    );
    let mut stopping = daemon.stop_notify();
    // The idle work runs every `idle_tick` while something is pending, and every heartbeat once the
    // daemon is quiet: an idle tick that only checks deadlines seconds away must not wake it 500 ms
    // at a time.
    let idle_wait = tokio::time::sleep(idle_tick);
    tokio::pin!(idle_wait);
    let mut panel = tokio::time::interval(Duration::from_millis(limits.panel_sample_ms.max(1)));
    panel.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut device_tick = tokio::time::interval(daemon.devices.borrow().interval());
    device_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let seat_refresh = Duration::from_millis(
        daemon
            .lanes()
            .settings()
            .get::<DaemonSettings>()
            .seat_refresh_ms
            .max(1),
    );
    let mut seat_tick = tokio::time::interval(seat_refresh);
    seat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The start top-up runs as a task, so the first tick waits one full period.
    let refill_secs = u64::from(
        daemon
            .lanes()
            .settings()
            .get::<LanesSettings>()
            .refill_tick_secs,
    );
    let mut refill_tick = (refill_secs > 0 && !lanes_elsewhere).then(|| {
        let period = Duration::from_secs(refill_secs);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick
    });
    let heartbeat_secs = daemon
        .lanes()
        .settings()
        .get::<DaemonSettings>()
        .heartbeat_secs;
    let mut heartbeat = (heartbeat_secs > 0).then(|| {
        let mut tick = tokio::time::interval(Duration::from_secs(heartbeat_secs));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick
    });
    let quiet_period = if heartbeat_secs > 0 {
        Duration::from_secs(heartbeat_secs).max(idle_tick)
    } else {
        idle_tick
    };
    let slow_limit = Duration::from_millis(
        daemon
            .lanes()
            .settings()
            .get::<DaemonSettings>()
            .slow_step_ms,
    );
    slow_step::set_poll_floor(slow_limit);
    stall_sample::start(
        paths.dir().to_path_buf(),
        daemon.lanes().settings().get::<DaemonSettings>(),
    )
    .context("start the stall monitor")?;
    // The accept loop starts at once. The stored roots open in this task after it; status, lanes and
    // sessions answer meanwhile, and every other request waits on `Registry::wait_roots_opened`.
    let labels: Vec<String> = daemon
        .registry()
        .roots()
        .specs()
        .iter()
        .map(|spec| spec.label.clone())
        .collect();
    let opener = daemon.clone();
    slow_step::spawn_named("serve_open_roots", async move {
        // The task is detached, so a panic in an open would otherwise leave the latch unset and every
        // gated request waiting for good. The guard sets it on unwind too, and names the panic.
        struct OpenedOnExit(Rc<Daemon>);
        impl Drop for OpenedOnExit {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    eprintln!(
                        "frank-daemon: a stored root's open panicked; requests that wait for the roots now run"
                    );
                }
                self.0.registry().mark_roots_opened();
            }
        }
        let _opened = OpenedOnExit(Rc::clone(&opener));
        for label in labels {
            if let Err(error) = opener.registry().open_root(&label, None).await {
                eprintln!("frank-daemon: open root `{label}`: {error:#}");
            }
        }
    });
    // The start reconcile reads the refill store, which may not answer, and the start top-up can launch a
    // unit, which waits on a worktree or a peer, so both run off the path to the accept loop. The
    // reconcile runs first, so the top-up sees the units it put back.
    let starter = daemon.clone();
    if !lanes_elsewhere {
        slow_step::spawn_named("serve_start_top_up", async move {
            lanes::refill::reconcile_stranded(starter.lanes()).await;
            lanes::refill::top_up(starter.lanes()).await;
        });
    }
    let publishing = Rc::new(Cell::new(false));
    let mut exit_reason = "stopped";
    // The start's lane target sweep ran in `load_lanes`; the heartbeat repeats it.
    let mut target_sweep_due = Instant::now() + LANE_TARGET_SWEEP_EVERY;
    let home = frank_machine::home_gone::Home::watch(&agent_dir, paths.dir());

    loop {
        tokio::select! {
            biased;
            _ = stopping.changed() => break,
            accepted = Daemon::accept_one(Rc::clone(&daemon)) => {
                let _arm = slow_step::arm("accept", slow_limit, &daemon);
                match accepted {
                    Ok(stream) => Daemon::admit(&daemon, stream).await,
                    Err(error) => Daemon::accept_backoff(error).await,
                }
            },
            accepted = Daemon::accept_tcp(Rc::clone(&daemon)) => {
                let _arm = slow_step::arm("accept_tcp", slow_limit, &daemon);
                match accepted {
                    Ok(stream) => Daemon::admit(&daemon, stream).await,
                    Err(error) => Daemon::accept_backoff(error).await,
                }
            },
            // Re-reads the two subscriber preconditions below: nothing else wakes this loop for a new one.
            _ = daemon.feed_joined.notified() => {}
            _ = panel.tick(), if daemon.feed_subscribers() != 0 => {
                let _arm = slow_step::arm("panel", slow_limit, &daemon);
                panel_task::spawn_publish(&daemon, &publishing);
            }
            _ = async {
                match refill_tick.as_mut() {
                    Some(tick) => tick.tick().await,
                    None => std::future::pending().await,
                }
            } => {
                let _arm = slow_step::arm("refill", slow_limit, &daemon);
                lanes::refill::tick(daemon.lanes())
            }
            _ = async {
                match heartbeat.as_mut() {
                    Some(tick) => tick.tick().await,
                    None => std::future::pending().await,
                }
            } => {
                let _arm = slow_step::arm("heartbeat", slow_limit, &daemon);
                stall_sample::beat();
                daemon.activation().heartbeat();
                if !lanes_elsewhere && Instant::now() >= target_sweep_due {
                    target_sweep_due = Instant::now() + LANE_TARGET_SWEEP_EVERY;
                    daemon.lanes().sweep_lane_targets();
                }
            }
            at = device_tick.tick(), if daemon.feed_subscribers() != 0 => {
                let _arm = slow_step::arm("devices", slow_limit, &daemon);
                daemon.poll_devices(at.into_std());
            }
            _ = seat_tick.tick() => {
                let _arm = slow_step::arm("seats", slow_limit, &daemon);
                daemon.lanes().refresh_seat_names(&daemon.settings_watch);
                lanes::settings_watch::tick(&daemon.settings_watch, daemon.registry());
                daemon.forwards.follow(daemon.lanes().held_generation());
                daemon.relay_listeners.follow(daemon.lanes().held_generation());
            }
            _ = &mut idle_wait => {
                slow_step::loop_lag(idle_wait.deadline().into_std(), slow_limit);
                let _arm = slow_step::arm("idle", slow_limit, &daemon);
                // First, and whatever the idle exit, lanes or clients: a held kit sets the idle exit to 0.
                if let Some(home) = home.as_ref().filter(|home| home.gone()) {
                    home_gone::exit(home);
                }
                daemon.keep_awake.borrow_mut().tick(daemon.in_flight());
                daemon.lanes().probe_due();
                daemon.lanes().stuck_due();
                daemon.reap_groups().await;
                // The tick can adopt a parent session, so it waits for the stored roots; a tick in
                // that window skips and runs on the next period.
                if daemon.registry().roots_are_open() {
                    inbox::tick(&daemon);
                    // The ask loop of the registered roots: a round starts here when its allowance or pause has cleared.
                    daemon.registry().tick_asks();
                    // Before eviction: a session it claims reads as compacting, so the eviction below leaves it.
                    idle_compact::sweep(daemon.registry());
                }
                let evicted = daemon.registry().evict_idle();
                if evicted > 0 {
                    eprintln!("frank-daemon: unloaded {evicted} idle sessions");
                    let settings = daemon.lanes().settings().get::<DaemonSettings>();
                    if settings.release_free_pages {
                        heap_release::release_free_pages(Duration::from_secs(settings.release_free_pages_gap_secs));
                    }
                    panel_task::spawn_publish(&daemon, &publishing);
                }
                if limits.idle_exit_secs > 0
                    && daemon.idle_quiet()
                    // A paused lane holds work that resumes when its provider answers; an exited daemon drops it.
                    && daemon.lanes().parked_lanes().is_empty()
                    // An ask paused on an allowance reset resumes when the quota window resets.
                    && !daemon.registry().asks_awaiting_resume()
                    && daemon.idle_for() >= Duration::from_secs(limits.idle_exit_secs)
                {
                    let note = format!("idle for {}s (daemon.idleExitSecs or daemon.scratchIdleExitSecs)", limits.idle_exit_secs);
                    log::exiting(&note);
                    frank_daemon_control::exit_history::record_crash(daemon.paths(), &note);
                    exit_reason = "idle exit";
                    break;
                }
                let period = if daemon.idle_needs_short_tick() {
                    idle_tick
                } else {
                    quiet_period
                };
                idle_wait.as_mut().reset(tokio::time::Instant::now() + period);
            }
        }
    }

    // The idle exit can break the loop with an expiry it just started; dropping the runtime would
    // lose its delivery.
    inbox::settle(&daemon, daemon.drain_cap).await;
    daemon.lanes().flush_short_batches();
    daemon.forwards.stop().await;
    daemon.listener.remove_socket();
    log::exiting(&format!(
        "pid {}: daemon exit: {exit_reason}",
        std::process::id()
    ));
    daemon.activation().mark_stopped();
    crate::descriptor::flush_descriptor_writer();
    daemon.release_exit_locks();
    let notice = notify::start(
        daemon.lanes().settings(),
        &format!("frank-daemon: daemon exit: {exit_reason}"),
    );
    if let Some(handle) = notice {
        let _ = handle.await;
    }
    eprintln!("frank-daemon: stopped");
    frank_session::session::store::flush_transcript_writer();
    crate::orch::flush_orch_writer();
    crate::lanes::runtime::lane_files::flush();
    frank_lanes::board::flush();
    crate::log::flush();
    frank_proc::process_groups::flush_records();
    frank_tools_lanes::msg::flush();
    Ok(ExitCode::SUCCESS)
}
