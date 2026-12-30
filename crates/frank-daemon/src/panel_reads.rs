//! The panel publish's reads from disk: the build tickets waiting, the live build slots, the
//! landing locks and the lanes whose result reached their launcher. The daemon takes them on the
//! blocking pool, so the serve thread only folds them.
//! The same blocking read carries an edit of the daemon's settings files to the process-wide values,
//! as does the seat-refresh tick ([`apply_process_edits`]).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use frank_panel_wire::ActivityKind;
use frank_runtime::generation::{BrokenSettings, InputStamp, StampCache, broken_settings};
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_settings::panel::PanelSettings;
use frank_tools_lanes::tools::task::spawn_settled::ledger_entries;

use crate::build_slots;
use crate::feed::fleet;
use crate::lanes::LaneRuntime;

/// A landing lock `tools/land-branch.sh` holds whose owning process is still alive.
pub struct GateLock {
    pub(crate) kind: ActivityKind,
    pub(crate) started_ms: u64,
}

/// The landing locks at `gate_root` that a live process holds, when each was taken.
fn read_gate_locks(gate_root: Option<&Path>) -> Vec<GateLock> {
    let Some(root) = gate_root else {
        return Vec::new();
    };
    [
        ("land.lock", ActivityKind::Gate),
        ("install.lock", ActivityKind::Update),
    ]
    .into_iter()
    .filter_map(|(lock, kind)| {
        let dir = root.join(lock);
        let live = fs::read_to_string(dir.join("pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
            .is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
        if !live {
            return None;
        }
        let started_ms = fs::metadata(&dir)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_millis() as u64)?;
        Some(GateLock { kind, started_ms })
    })
    .collect()
}

/// The panel publish's reads from disk: the build tickets waiting, the live build slots, the
/// landing locks and the delivered lanes.
#[derive(Default)]
pub struct DiskReads {
    pub tickets: Vec<build_slots::Ticket>,
    pub holds: Vec<build_slots::Hold>,
    pub gate_locks: Vec<GateLock>,
    pub fleet: fleet::Files,
    /// The lanes whose latest run's result reached their launcher, by its children ledger.
    pub delivered: HashSet<String>,
}

/// The lanes whose latest run's result reached their launcher, by the children ledgers in `ledgers`.
pub fn delivered_lanes(ledgers: &BTreeSet<PathBuf>) -> HashSet<String> {
    let mut delivered = HashSet::new();
    for dir in ledgers {
        delivered.extend(
            ledger_entries(dir)
                .iter()
                .filter(|entry| entry.delivered)
                .filter_map(|entry| entry.lane.clone()),
        );
    }
    delivered
}

pub fn read_disk(
    slot_queue: Option<&Path>,
    slot_dir: Option<&Path>,
    gate_root: Option<&Path>,
) -> DiskReads {
    DiskReads {
        tickets: slot_queue
            .map(build_slots::live_tickets)
            .unwrap_or_default(),
        holds: slot_dir.map(build_slots::live_holds).unwrap_or_default(),
        gate_locks: read_gate_locks(gate_root),
        fleet: fleet::Files::default(),
        delivered: HashSet::new(),
    }
}

/// Applies an edit of the daemon's own settings to the process-wide values (the OAuth, login, ship,
/// usage and credential limits), with `Setup::load_quiet_in` of the daemon's own folder. The input
/// stamp covers the profiles too, since a profile's `[settings]` can set these values. The panel
/// publish and the seat-refresh tick both check it; clones share the last load's stamp.
#[derive(Clone)]
pub(crate) struct ProcessSettings {
    setup: Arc<Setup>,
    /// The process's cache, shared with the lanes resolver: one walk per set of inputs in each
    /// `daemon.generationStampTtlMs` window.
    stamps: Arc<StampCache>,
    /// The stamp the last load was taken at. Held across the load, so two checks never overlap.
    seen: Arc<Mutex<Option<InputStamp>>>,
}

/// The daemon's [`ProcessSettings`], for the seat-refresh tick.
static PROCESS: OnceLock<ProcessSettings> = OnceLock::new();

/// [`ProcessSettings::apply_edits`] on the daemon's settings; nothing in a process that built none.
pub(crate) fn apply_process_edits() {
    if let Some(settings) = PROCESS.get() {
        settings.apply_edits();
    }
}

impl ProcessSettings {
    pub(crate) fn new(setup: Arc<Setup>) -> Self {
        let ttl = setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .generation_stamp_ttl_ms;
        let settings = Self {
            setup,
            stamps: StampCache::shared(Duration::from_millis(ttl)),
            seen: Arc::default(),
        };
        // The first one built is the process's; a daemon builds one.
        PROCESS.get_or_init(|| settings.clone());
        settings
    }

    /// Loads and applies the settings when an input changed since the last check. It reads
    /// disk, so it runs on a blocking thread. The stamp is recorded before the load, so an edit made
    /// during the load is applied by the next check. `seen` is locked across the load, so concurrent
    /// callers load once for one stamp.
    pub(crate) fn apply_edits(&self) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.stamps.stamp(&self.setup);
        if *seen == Some(now) {
            return;
        }
        *seen = Some(now);
        if let Err(error) = Setup::load_quiet_in(self.setup.cwd.clone(), None) {
            let project = self
                .setup
                .cwd
                .join(&self.setup.app.project_config_dir)
                .join(frank_settings::FILE);
            match broken_settings(&self.setup.global_file, &project) {
                Some(broken) => note_broken_settings(&broken),
                None => eprintln!("frank-daemon: edited settings not applied: {error:#}"),
            }
        }
    }
}

/// Logs a settings file that does not load, once per change of the file, however many spawns and
/// refreshes meet it.
pub(crate) fn note_broken_settings(broken: &BrokenSettings) {
    static NOTED: Mutex<BTreeMap<PathBuf, Option<SystemTime>>> = Mutex::new(BTreeMap::new());
    let mut noted = NOTED.lock().unwrap_or_else(PoisonError::into_inner);
    if noted.insert(broken.file.clone(), broken.modified) != Some(broken.modified) {
        eprintln!(
            "frank-daemon: edited settings not applied, the last ones that loaded stay: {}",
            broken.line
        );
    }
}

/// Takes [`read_disk`] for `lanes`' directories on the blocking pool, after applying a settings edit
/// there. A read that panicked reads as nothing on disk, so the publish still folds the rest of the
/// document.
pub(crate) async fn read_off_thread(
    lanes: &LaneRuntime,
    settings: &Arc<ProcessSettings>,
    fleet_cache: &Arc<Mutex<fleet::Cache>>,
) -> DiskReads {
    let queue = lanes.slot_queue_dir();
    let slots = lanes.slot_dir();
    let gate = lanes.gate_root();
    let settings = Arc::clone(settings);
    let panel = lanes.settings().get::<PanelSettings>();
    let (tail, rows) = (panel.fleet_tail_bytes, panel.fleet_rows);
    // A ledger path that does not expand is reported by the refill pass, which reads it too.
    let landings = lanes.landings_path().ok();
    let gate_steps = frank_settings::gate::steps_file(lanes.agent_dir());
    let fleet_cache = Arc::clone(fleet_cache);
    let ledgers = lanes.ledger_dirs();
    tokio::task::spawn_blocking(move || {
        settings.apply_edits();
        let mut reads = read_disk(queue.as_deref(), slots.as_deref(), gate.as_deref());
        reads.fleet = fleet_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read(landings.as_deref(), &gate_steps, tail, rows);
        reads.delivered = delivered_lanes(&ledgers);
        reads
    })
    .await
    .unwrap_or_default()
}
