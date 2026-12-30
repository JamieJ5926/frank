//! A's daemon owns one ssh forward supervisor per configured `[machines.<name>]`.
//!
//! The daemon is the single owner, so two root sessions on this machine never race an `ssh -L`
//! onto the same `<daemon.dir>/peers/<name>.sock`: they connect to the socket the daemon keeps up.
//! A row that sets a non-empty `relaySocket` also gets a reverse `ssh -R` forward to this daemon's
//! relay listener socket, supervised on its own so its restarts do not interrupt the `-L` forward.
//! A scratch daemon gets no reverse forward.
//! The owner follows `[machines]` on each seat-refresh tick (`Forwards::follow`): a removed row
//! stops, a changed row stops and then starts, a new row starts, and an unchanged row keeps its forward.
//! Each forward has a task that writes a daemon.log line when its link changes state (`log_changes`).
//!
//! Source: old Frank `crates/frank_daemon/src/forward.rs` (one supervised forward per peer).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use frank_runtime::generation::Generation;
use frank_panel_wire::redact_url;
use frank_runtime::relay::forward_spec;
use frank_settings::Settings;
use frank_settings::remote::{Machine, MachinesSettings, RemoteSettings};
use frank_settings::rpc::RpcSettings;
use crate::transport::{InheritedForward, owned_inherited_fd};
use frank_rpc::forward::{
    Forward, ForwardError, ForwardKind, ForwardPolicy, ForwardRow, ForwardSpec, ForwardState,
    HelloProbe, SpecError,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The shortest time between two lines about a forward that stays down.
const DOWN_REMINDER: Duration = Duration::from_secs(600);

/// The supervisors' policy: the hello probe from `remote.helloIntervalSecs`, `remote.helloTimeoutSecs`
/// and `remote.helloFailures`, and the reply cap of the daemon wire, `rpc.replyMaxBytes`.
pub fn policy(settings: &Settings) -> ForwardPolicy {
    let remote = settings.get::<RemoteSettings>();
    ForwardPolicy {
        hello: Some(HelloProbe {
            interval: Duration::from_secs(remote.hello_interval_secs),
            timeout: Duration::from_secs(remote.hello_timeout_secs),
            failures: remote.hello_failures,
            reply_max_bytes: settings.get::<RpcSettings>().reply_max_bytes,
        }),
        ..ForwardPolicy::default()
    }
}

/// The running forwards, one per forward row: a machine name for its `-L` forward and
/// `<name>:relay` for its `-R` forward when the row sets `relaySocket` and this daemon may open
/// reverse forwards. `owner` is `None` for a
/// daemon that never forwards: a lane-scoped daemon, or a root daemon whose lanes run elsewhere.
pub struct Forwards {
    owner: Option<Rc<Owner>>,
}

/// The forwards of the daemon that owns them, and the reconcile that keeps them in step with `[machines]`.
struct Owner {
    daemon_dir: PathBuf,
    /// Whether this daemon may open reverse relay forwards.
    relay: bool,
    running: RefCell<BTreeMap<String, Running>>,
    /// The generation the forwards were last reconciled against.
    seen: RefCell<Option<Arc<Generation>>>,
    /// The reconcile in flight, if any.
    task: RefCell<Option<JoinHandle<()>>>,
    /// Set by `Forwards::stop`: no reconcile starts after it.
    stopping: Cell<bool>,
    /// The unchanged, live reverse forwards kept running across the handover exec, holding their
    /// ssh children and lease descriptors open until `exec` replaces this image.
    kept_for_exec: RefCell<Vec<Running>>,
}

struct Running {
    spec: ForwardSpec,
    forward: Forward,
}

impl Running {
    fn start(spec: ForwardSpec, policy: &ForwardPolicy) -> Self {
        let forward = Forward::start(spec.clone(), policy.clone());
        Self::supervised(spec, forward, policy)
    }

    fn adopt(spec: ForwardSpec, policy: &ForwardPolicy, item: &InheritedForward) -> Option<Self> {
        // SAFETY of `owned_inherited_fd`: the carry handed this process sole ownership of these
        // distinct fds. `Forward::adopt` closes both and returns None unless `pid` is our live child.
        let lease = owned_inherited_fd(item.lease_fd)?;
        let stderr = owned_inherited_fd(item.stderr_fd)?;
        let forward = Forward::adopt(spec.clone(), policy.clone(), item.pid, lease, stderr)?;
        Some(Self::supervised(spec, forward, policy))
    }

    fn supervised(spec: ForwardSpec, forward: Forward, policy: &ForwardPolicy) -> Self {
        let kind = match spec.kind() {
            ForwardKind::Peer => "lanes",
            ForwardKind::Relay => "relay",
        };
        let label = format!("machine {}: {kind} forward", spec.name());
        // How long the hello probe takes to kill a wedged link, plus a second for the kill.
        let settle = policy.hello.as_ref().map_or(Duration::ZERO, |hello| {
            (hello.interval + hello.timeout) * hello.failures + Duration::from_secs(1)
        });
        tokio::spawn(log_changes(label, forward.subscribe(), settle));
        Self { spec, forward }
    }
}

/// Writes one daemon.log line each time the forward goes up, goes down or stops, with how long the
/// state before it lasted and, on a drop, the error. Retries write nothing, and a forward that stays
/// down is named again at most every `DOWN_REMINDER`. After a drop for want of a hello, ssh reaches
/// `Up` again however dead the far daemon is, so that `Up` is written only once it has lasted
/// `settle`. Returns when the supervisor ends.
async fn log_changes(label: String, mut states: watch::Receiver<ForwardState>, settle: Duration) {
    let secs = |from: SystemTime, to: SystemTime| to.duration_since(from).unwrap_or_default().as_secs();
    // The last state written, and when it began.
    let (mut written, mut since) = ("starting", SystemTime::now());
    let mut last_line = Instant::now();
    let mut wedged = false;
    // When an `Up` not yet written is due.
    let mut due: Option<Instant> = None;
    loop {
        let state = states.borrow_and_update().clone();
        match state {
            ForwardState::Starting => {}
            ForwardState::Up { since: up, .. } if written != "up" => {
                let wait = if wedged { settle } else { Duration::ZERO };
                if *due.get_or_insert_with(|| Instant::now() + wait) <= Instant::now() {
                    eprintln!("frank-daemon: {label} up after {}s {written}", secs(since, up));
                    (written, since, due) = ("up", up, None);
                }
            }
            ForwardState::Up { .. } => due = None,
            ForwardState::Down {
                since: down,
                last_error,
                ..
            } => {
                due = None;
                wedged = last_error == ForwardError::NoHello;
                if written != "down" {
                    let error = one_line(&last_error);
                    eprintln!(
                        "frank-daemon: {label} down after {}s {written}: {error}",
                        secs(since, down)
                    );
                    (written, since, last_line) = ("down", down, Instant::now());
                } else if last_line.elapsed() >= DOWN_REMINDER {
                    let error = one_line(&last_error);
                    eprintln!(
                        "frank-daemon: {label} still down after {}s: {error}",
                        secs(since, down)
                    );
                    last_line = Instant::now();
                }
            }
            ForwardState::Stopped => {
                let now = SystemTime::now();
                eprintln!("frank-daemon: {label} stopped after {}s {written}", secs(since, now));
                return;
            }
        }
        tokio::select! {
            changed = states.changed() => if changed.is_err() {
                return;
            },
            () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {}
        }
    }
}

/// The error on one line, with the user and password taken out of every address ssh wrote.
fn one_line(error: &ForwardError) -> String {
    let words: Vec<String> = error
        .to_string()
        .split_whitespace()
        .map(|word| {
            if word.contains('@') {
                redact_url(word)
            } else {
                word.to_owned()
            }
        })
        .collect();
    words.join(" ")
}

/// The forward spec of each forward that a machine row asks for, by row name: the peer forward
/// under `<name>`, and the reverse relay forward under `<name>:relay` when `relay` is true and
/// `relaySocket` is set and not empty. A machine whose settings cannot make a forward is logged and
/// left out.
fn specs(daemon_dir: &Path, machines: &[Machine], relay: bool) -> BTreeMap<String, ForwardSpec> {
    let mut specs = BTreeMap::new();
    for machine in machines {
        match ForwardSpec::new(daemon_dir, &machine.name, &machine.ssh, &machine.socket) {
            Ok(spec) => {
                specs.insert(machine.name.clone(), spec);
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: no forward for machine {}: {error}",
                    machine.name
                );
            }
        }
        let Some(relay_socket) = machine.relay_socket.as_deref().filter(|_| relay) else {
            continue;
        };
        match relay_spec(daemon_dir, machine, relay_socket) {
            Ok(Some(spec)) => {
                specs.insert(format!("{}:relay", machine.name), spec);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "frank-daemon: no relay forward for machine {}: {error}",
                    machine.name
                );
            }
        }
    }
    specs
}

/// The reverse forward for `machine`'s non-empty `relaySocket`, if it sets one.
fn relay_spec(
    daemon_dir: &Path,
    machine: &Machine,
    relay_socket: &(impl AsRef<Path> + ?Sized),
) -> Result<Option<ForwardSpec>, SpecError> {
    let remote: &Path = relay_socket.as_ref();
    if remote.as_os_str().is_empty() {
        return Ok(None);
    }
    forward_spec(daemon_dir, &machine.name, &machine.ssh, remote).map(Some)
}

impl Forwards {
    /// No forwards at all: what a lane-scoped daemon gets. `follow` and `stop` do nothing for it.
    pub fn off() -> Self {
        Self { owner: None }
    }

    /// Start one supervisor per machine and own them. Must be called inside a tokio runtime.
    pub fn start(
        daemon_dir: &Path,
        machines: &[Machine],
        policy: &ForwardPolicy,
        relay: bool,
        adopted: Vec<InheritedForward>,
    ) -> Self {
        let desired = specs(daemon_dir, machines, relay);
        let mut running: BTreeMap<String, Running> = BTreeMap::new();
        for item in &adopted {
            let row = format!("{}:relay", item.name);
            let Some(spec) = desired
                .get(&row)
                .filter(|spec| spec.kind() == ForwardKind::Relay && !running.contains_key(&row))
            else {
                // Not a relay row this image wants: close its lease so its ssh ends rather than
                // becoming an orphan that races a fresh `-R` on the same peer socket.
                if let Some(fd) = owned_inherited_fd(item.lease_fd) {
                    drop(fd);
                }
                if let Some(fd) = owned_inherited_fd(item.stderr_fd) {
                    drop(fd);
                }
                continue;
            };
            if let Some(entry) = Running::adopt(spec.clone(), policy, item) {
                running.insert(row, entry);
            }
        }
        for (name, spec) in desired {
            if !running.contains_key(&name) {
                running.insert(name, Running::start(spec, policy));
            }
        }
        Self {
            owner: Some(Rc::new(Owner {
                daemon_dir: daemon_dir.to_path_buf(),
                relay,
                running: RefCell::new(running),
                seen: RefCell::new(None),
                task: RefCell::new(None),
                stopping: Cell::new(false),
                kept_for_exec: RefCell::new(Vec::new()),
            })),
        }
    }

    /// Prepare the forwards for a handover exec: stop every `-L` forward, and stop every `-R`
    /// forward that is not `Up` or whose spec differs from `target_machines` (`None` stops all of
    /// them). The kept `-R` forwards keep running here, owning their leases until the exec; on a
    /// failed exec the process exits and the kernel closes their leases.
    pub async fn stop_for_exec(&self, target_machines: Option<&[Machine]>) {
        let Some(owner) = &self.owner else { return };
        owner.stopping.set(true);
        let task = owner.task.borrow_mut().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        let running = std::mem::take(&mut *owner.running.borrow_mut());
        let desired =
            target_machines.map(|machines| specs(&owner.daemon_dir, machines, owner.relay));
        let mut kept = Vec::new();
        for (name, entry) in running {
            let carry = desired.as_ref().is_some_and(|wanted| {
                entry.spec.kind() == ForwardKind::Relay
                    && wanted.get(&name) == Some(&entry.spec)
                    && matches!(entry.forward.state(), ForwardState::Up { .. })
                    && entry.forward.live_lease().is_some()
            });
            if carry {
                kept.push(entry);
            } else {
                entry.forward.stop().await;
            }
        }
        *owner.kept_for_exec.borrow_mut() = kept;
    }

    /// The live reverse forwards held for the exec and their current lease descriptors. Only call
    /// synchronously right before `exec_self`, with no await before `command.exec`.
    pub fn relay_carry_for_exec(&self) -> Vec<InheritedForward> {
        let Some(owner) = &self.owner else {
            return Vec::new();
        };
        owner
            .kept_for_exec
            .borrow()
            .iter()
            .filter_map(|entry| {
                let (pid, lease_fd, stderr_fd) = entry.forward.live_lease()?;
                Some(InheritedForward {
                    name: entry.spec.name().to_owned(),
                    pid,
                    lease_fd,
                    stderr_fd,
                })
            })
            .collect()
    }

    /// Bring the forwards in step with the `[machines]` rows of `held`, the generation the seat
    /// resolver holds. Called on each seat-refresh tick. It returns at once when this daemon owns no
    /// forwards, when `held` is the generation already reconciled, or when a reconcile is in flight.
    /// Otherwise a removed or changed row is stopped, and a new or changed row starts only after every
    /// stop has finished, because both use the same local socket path. An unchanged row is not touched.
    /// Must be called inside a tokio runtime.
    pub fn follow(&self, held: Option<Arc<Generation>>) {
        let Some(owner) = &self.owner else { return };
        let Some(held) = held else { return };
        if owner.stopping.get()
            || owner
                .task
                .borrow()
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            || owner
                .seen
                .borrow()
                .as_ref()
                .is_some_and(|seen| Arc::ptr_eq(seen, &held))
        {
            return;
        }
        let machines = held
            .setup
            .global_only
            .settings
            .get::<MachinesSettings>()
            .list();
        let desired = specs(&owner.daemon_dir, &machines, owner.relay);
        let (stale, fresh) = {
            let mut running = owner.running.borrow_mut();
            let changed: Vec<String> = running
                .iter()
                .filter(|(name, entry)| desired.get(*name) != Some(&entry.spec))
                .map(|(name, _)| name.clone())
                .collect();
            let stale: Vec<Running> = changed
                .iter()
                .filter_map(|name| running.remove(name))
                .collect();
            let fresh: Vec<(String, ForwardSpec)> = desired
                .into_iter()
                .filter(|(name, _)| !running.contains_key(name))
                .collect();
            (stale, fresh)
        };
        if stale.is_empty() && fresh.is_empty() {
            *owner.seen.borrow_mut() = Some(held);
            return;
        }
        let task_policy = policy(&held.setup.global_only.settings);
        let task_owner = Rc::clone(owner);
        let task = crate::slow_step::spawn_named("peers_forward_apply", async move {
            for entry in stale {
                entry.forward.stop().await;
            }
            for (name, spec) in fresh {
                let entry = Running::start(spec, &task_policy);
                task_owner.running.borrow_mut().insert(name, entry);
            }
            *task_owner.seen.borrow_mut() = Some(held);
        });
        *owner.task.borrow_mut() = Some(task);
    }

    pub fn rows(&self) -> Vec<ForwardRow> {
        let Some(owner) = &self.owner else {
            return Vec::new();
        };
        owner
            .running
            .borrow()
            .iter()
            .map(|(name, running)| ForwardRow {
                name: name.clone(),
                state: running.forward.state(),
            })
            .collect()
    }

    /// Wait for a reconcile in flight, then kill every ssh and remove every forward socket. A second
    /// call finds nothing to stop.
    pub async fn stop(&self) {
        let Some(owner) = &self.owner else { return };
        owner.stopping.set(true);
        let task = owner.task.borrow_mut().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        let running = std::mem::take(&mut *owner.running.borrow_mut());
        let kept = std::mem::take(&mut *owner.kept_for_exec.borrow_mut());
        for (_, entry) in running {
            entry.forward.stop().await;
        }
        for entry in kept {
            entry.forward.stop().await;
        }
    }
}
