//! The key holder's relay listener: one socket per `[machines.<name>]` row that sets `relaySocket`,
//! under `<daemon.dir>/relay/<name>.sock`. A placing daemon's ssh `-R` reaches the socket there and
//! each accepted connection is one `RelayServer::serve` call; its valid calls are capped at
//! `relay.maxInFlight` per machine.
//! The owner follows `[machines]` on each seat-refresh tick (`RelayListeners::follow`): a row that
//! gains `relaySocket` is bound, a removed row or one that lost the key stops accepting and its
//! socket file is removed, and an unchanged row keeps its listener. A failed bind is retried on
//! every tick.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use frank_runtime::generation::Generation;
use frank_runtime::relay::RelayServer;
use frank_settings::relay::RelaySettings;
use frank_settings::remote::{Machine, MachinesSettings};
use tokio::net::UnixListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::perms;
use crate::transport::{InheritedListener, socket_is_live};

/// The directory under `daemon.dir` holding the relay sockets.
const RELAY_DIR: &str = "relay";

/// The relay listeners, one per machine whose row sets `relaySocket`, all serving on one
/// `RelayServer`.
pub struct RelayListeners {
    dir: PathBuf,
    server: Rc<RelayServer>,
    /// The accept task and borrowed listener fd of each bound listener, by machine name.
    running: RefCell<BTreeMap<String, BoundListener>>,
    /// The last bind error logged for each wanted machine that has no listener yet.
    failed: RefCell<BTreeMap<String, String>>,
    /// The generation the listeners were last reconciled against.
    seen: RefCell<Option<Arc<Generation>>>,
}

/// One bound listener: its accept task owns the `UnixListener`, and `fd` borrows that descriptor
/// for `keep_open_for_exec` while `task` has not finished.
struct BoundListener {
    fd: RawFd,
    dev: u64,
    ino: u64,
    task: JoinHandle<()>,
}

impl RelayListeners {
    /// Bind the listeners `machines` asks for (adopting `adopted` listeners left open by a previous
    /// image's exec carry first, and closing or ignoring any that no row wants) and serve every
    /// connection on `server`. Must be called inside a tokio `LocalSet`.
    pub fn start(
        daemon_dir: &Path,
        machines: &[Machine],
        server: Rc<RelayServer>,
        relay_max_in_flight: u32,
        adopted: Vec<InheritedListener>,
    ) -> Self {
        let listeners = Self {
            dir: daemon_dir.join(RELAY_DIR),
            server,
            running: RefCell::new(BTreeMap::new()),
            failed: RefCell::new(BTreeMap::new()),
            seen: RefCell::new(None),
        };
        listeners.adopt(adopted, machines, relay_max_in_flight);
        listeners.reconcile(machines, relay_max_in_flight);
        listeners
    }

    fn adopt(&self, adopted: Vec<InheritedListener>, machines: &[Machine], relay_max_in_flight: u32) {
        let wanted: BTreeSet<&str> = machines
            .iter()
            .filter(|machine| machine.relay_socket.is_some())
            .map(|machine| machine.name.as_str())
            .collect();
        let permits = usize::try_from(relay_max_in_flight).unwrap_or(usize::MAX);
        for item in adopted {
            let Some(fd) = crate::transport::owned_inherited_fd(item.fd) else {
                continue;
            };
            if !wanted.contains(item.name.as_str()) || self.running.borrow().contains_key(&item.name)
            {
                drop(fd);
                continue;
            }
            let path = self.socket_path(&item.name);
            match crate::transport::adopt_relay_listener(fd, &path, item.dev, item.ino) {
                Ok(listener) => {
                    self.failed.borrow_mut().remove(&item.name);
                    let task = crate::slow_step::spawn_named(
                        "relay_listen_accept",
                        accept(
                            listener,
                            Arc::new(Semaphore::new(permits)),
                            Rc::clone(&self.server),
                            item.name.clone(),
                        ),
                    );
                    self.running.borrow_mut().insert(
                        item.name,
                        BoundListener {
                            fd: item.fd,
                            dev: item.dev,
                            ino: item.ino,
                            task,
                        },
                    );
                }
                Err(error) => {
                    eprintln!("frank-daemon: cannot adopt relay listener {}: {error}", item.name);
                }
            }
        }
    }

    /// The `(machine, fd, dev, ino)` items of live relay listeners for the next image to adopt
    /// across exec. Only call synchronously right before exec, with no await before `command.exec`.
    pub fn carry_fds(&self) -> Vec<(String, RawFd, u64, u64)> {
        self.running
            .borrow()
            .iter()
            .filter(|(_, bound)| !bound.task.is_finished())
            .map(|(name, bound)| (name.clone(), bound.fd, bound.dev, bound.ino))
            .collect()
    }

    /// Keep the listeners still wanted by `machines` open across the exec; stop any other listener
    /// and remove its socket file.
    pub fn retain_for_exec(&self, machines: &[Machine]) {
        let wanted: BTreeSet<&str> = machines
            .iter()
            .filter(|machine| machine.relay_socket.is_some())
            .map(|machine| machine.name.as_str())
            .collect();
        self.stop_matching(|name| !wanted.contains(name));
    }

    /// Stop every relay listener and remove its socket file. Used before a non-carry handover.
    pub async fn stop(&self) {
        let running = std::mem::take(&mut *self.running.borrow_mut());
        for (name, bound) in running {
            bound.task.abort();
            let _ = bound.task.await;
            remove_socket_file(&self.socket_path(&name));
        }
    }

    fn stop_matching(&self, remove: impl Fn(&str) -> bool) {
        self.running.borrow_mut().retain(|name, bound| {
            if remove(name) {
                bound.task.abort();
                remove_socket_file(&self.socket_path(name));
                false
            } else {
                true
            }
        });
    }

    /// Bring the listeners in step with the `[machines]` rows of `held`, the generation the seat
    /// resolver holds. Called on each seat-refresh tick. It returns at once when `held` is the
    /// generation already reconciled and no bind waits for a retry. A new listener takes
    /// `relay.maxInFlight` from `held`; an unchanged row is not touched.
    ///
    /// Stopping a listener aborts its accept task only: calls already being served are separate
    /// tasks and finish on their own, while a connection still waiting for an in-flight slot is
    /// closed with the accept task.
    pub fn follow(&self, held: Option<Arc<Generation>>) {
        let Some(held) = held else { return };
        if self.failed.borrow().is_empty()
            && self
                .seen
                .borrow()
                .as_ref()
                .is_some_and(|seen| Arc::ptr_eq(seen, &held))
        {
            return;
        }
        let settings = &held.setup.global_only.settings;
        self.reconcile(
            &settings.get::<MachinesSettings>().list(),
            settings.get::<RelaySettings>().relay_max_in_flight,
        );
        *self.seen.borrow_mut() = Some(held);
    }

    fn reconcile(&self, machines: &[Machine], relay_max_in_flight: u32) {
        let wanted: BTreeSet<&str> = machines
            .iter()
            .filter(|machine| machine.relay_socket.is_some())
            .map(|machine| machine.name.as_str())
            .collect();
        let mut running = self.running.borrow_mut();
        let mut failed = self.failed.borrow_mut();
        running.retain(|name, bound| {
            let keep = wanted.contains(name.as_str());
            if !keep {
                bound.task.abort();
                remove_socket_file(&self.socket_path(name));
            }
            keep
        });
        failed.retain(|name, _| wanted.contains(name.as_str()));
        let permits = usize::try_from(relay_max_in_flight).unwrap_or(usize::MAX);
        for name in wanted {
            if running.contains_key(name) {
                continue;
            }
            let path = self.socket_path(name);
            let bound = prepare_dir(&self.dir)
                .map_err(|error| format!("{}: {error}", self.dir.display()))
                .and_then(|()| bind(&path).map_err(|error| error.to_string()))
                .and_then(|listener| {
                    std::fs::metadata(&path)
                        .map(|meta| (listener, meta.dev(), meta.ino()))
                        .map_err(|error| error.to_string())
                });
            match bound {
                Ok((listener, dev, ino)) => {
                    failed.remove(name);
                    let fd = listener.as_raw_fd();
                    let task = crate::slow_step::spawn_named("relay_listen_accept", accept(
                        listener,
                        Arc::new(Semaphore::new(permits)),
                        Rc::clone(&self.server),
                        name.to_owned(),
                    ));
                    running.insert(name.to_owned(), BoundListener { fd, dev, ino, task });
                }
                Err(error) => {
                    if failed.get(name) != Some(&error) {
                        eprintln!("frank-daemon: no relay listener for machine {name}: {error}");
                        failed.insert(name.to_owned(), error);
                    }
                }
            }
        }
    }

    /// `Machine::new` limits a name to ASCII letters, digits, `-` and `_`, so it is a file name.
    fn socket_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.sock"))
    }
}

/// Remove `path` (a socket file whose listener is being stopped), ignoring an absent file.
fn remove_socket_file(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "frank-daemon: remove relay socket {}: {error}",
            path.display()
        );
    }
}

/// Creates `dir` and keeps it owner-only, as the sockets inside it are.
fn prepare_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    perms::restrict(dir, 0o700)
}

/// Bind `path`, replacing a stale socket the way `UnixSocketListener::bind` does; a live socket is
/// refused rather than stolen.
fn bind(path: &Path) -> io::Result<UnixListener> {
    if socket_is_live(path) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("refusing to replace live socket {}", path.display()),
        ));
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("remove stale socket {}: {error}", path.display()),
            ));
        }
    }
    let listener = UnixListener::bind(path)?;
    perms::restrict(path, 0o600)?;
    Ok(listener)
}

/// Closes a machine's slots when its accept task ends, so a call still waiting for one is dropped
/// with the listener; calls already holding a slot run on.
struct CloseOnDrop(Arc<Semaphore>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Accepts connections for one machine, each served as its own local task. `RelayServer::serve`
/// takes a slot of `permits` once it has a valid request, so a call past the in-flight cap waits
/// there while an invalid request is refused at once.
async fn accept(
    listener: UnixListener,
    permits: Arc<Semaphore>,
    server: Rc<RelayServer>,
    machine: String,
) {
    let slots = CloseOnDrop(permits);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("frank-daemon: relay accept for {machine}: {error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let permits = Arc::clone(&slots.0);
        let server = Rc::clone(&server);
        let machine = machine.clone();
        crate::slow_step::spawn_named("relay_listen_serve", async move {
            if let Err(error) = server.serve(stream, machine.clone(), &permits).await {
                eprintln!("frank-daemon: relay call for {machine}: {error:#}");
            }
        });
    }
}
