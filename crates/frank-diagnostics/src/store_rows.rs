//! The store sizes `frank doctor` reports: the session transcripts, the sessions and metrics sqlite
//! files, the land state, the scratch root, the lane worktrees, the agent data and home, and each
//! `[[doctor.extraStores]]` row. Each row names the store's path, its size on disk, its 24 h and 7 d
//! change and its cap. Each run measures the database files; a directory store is walked only when its
//! last sample is `doctor.storeWalkHours` old, and until then its row reuses that sample and says when
//! it was taken. A sample over a cap its row judges is never reused, so a cleaned store passes on the
//! next run. Samples append to `data/store-sizes.tsv`, and rows older than 24 h are thinned to one
//! per store per day. The sampling runs on its own thread and only reads the stores.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;

use anyhow::{Context, Result};
use chrono::{Local, NaiveDateTime, TimeDelta};
use frank_archive::session_archive::archive_path;
use frank_fs::durable_write::durable_write;
use frank_fs::path_utils::{expand_tilde, resolve_under};
use frank_runtime::runtime::setup::Setup;
use frank_settings::gate::{self, GateSettings};
use frank_settings::lanes::LanesSettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::sessions::SessionsSettings;
use frank_settings::silent::DoctorSettings;
use tokio_util::sync::CancellationToken;

use crate::doctor::Check;

const GIB: u64 = 1024 * 1024 * 1024;
const HEADER: &str = "ts\tstore\tpath\tbytes\tmeasure";
const LEGACY_HEADER: &str = "ts\tstore\tpath\tbytes";
const TS_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
const DAY: TimeDelta = TimeDelta::hours(24);
/// How far from `now - DAY` a sample may be and still count as the 24 h baseline.
const DAY_TOLERANCE: TimeDelta = TimeDelta::hours(12);
const WEEK: TimeDelta = TimeDelta::days(7);
const WEEK_TOLERANCE: TimeDelta = TimeDelta::hours(24);

/// How a store's bytes are counted. Samples are only compared with samples of the same measure.
#[derive(Clone, Copy)]
enum Measure {
    /// Every file under a directory.
    Tree,
    /// The sqlite file plus its `-wal` and `-shm` sidecars.
    Sqlite,
}

impl Measure {
    /// The fifth TSV column. Sqlite rows have none, so 4-column history keeps counting for them.
    fn column(self) -> &'static str {
        match self {
            Measure::Tree => "tree",
            Measure::Sqlite => "",
        }
    }
}

/// What bounds a store, read from the settings row that owns it.
enum Cap {
    Bytes(u64),
    None,
}

impl Cap {
    /// A cap in GiB where 0 means none.
    fn gib(max_gb: u64) -> Self {
        if max_gb > 0 {
            Cap::Bytes(max_gb.saturating_mul(GIB))
        } else {
            Cap::None
        }
    }

    fn label(&self) -> String {
        match self {
            Cap::Bytes(bytes) if bytes % GIB == 0 => format!("cap {} GiB", bytes / GIB),
            Cap::Bytes(bytes) => format!("cap {:.1} GiB", *bytes as f64 / GIB as f64),
            Cap::None => "no cap".to_string(),
        }
    }
}

struct Store {
    name: Cow<'static, str>,
    path: PathBuf,
    measure: Measure,
    cap: Cap,
    /// `None`: another doctor row judges the cap, so this row shows it and never fails for it.
    over_cap_fix: Option<Cow<'static, str>>,
}

impl Store {
    fn tree(name: &'static str, path: PathBuf) -> Self {
        Store {
            name: name.into(),
            path,
            measure: Measure::Tree,
            cap: Cap::None,
            over_cap_fix: None,
        }
    }

    fn capped(mut self, cap: Cap, fix: impl Into<Cow<'static, str>>) -> Self {
        self.cap = cap;
        self.over_cap_fix = Some(fix.into());
        self
    }

    /// Whether this row fails at `bytes`: over a cap that this row, not another one, judges.
    fn over_cap(&self, bytes: u64) -> bool {
        self.over_cap_fix.is_some() && matches!(self.cap, Cap::Bytes(cap) if bytes > cap)
    }
}

/// The store sampling running on its own thread beside the other doctor checks.
pub(crate) struct Sampling {
    done: CancellationToken,
    thread: thread::JoinHandle<Vec<Check>>,
}

impl Sampling {
    pub(crate) fn start(setup: &Setup) -> Result<Self> {
        let (stores, rejected) = stores(setup)?;
        let data = setup.agent_dir.join("data");
        let walk_hours = setup
            .global_only
            .settings
            .get::<DoctorSettings>()
            .store_walk_hours;
        let done = CancellationToken::new();
        // Cancels when the thread ends, by return or by panic.
        let guard = done.clone().drop_guard();
        let thread = thread::Builder::new()
            .name("doctor-stores".to_string())
            .spawn(move || {
                let _guard = guard;
                let mut rows = sample(stores, &data, walk_hours);
                rows.extend(rejected);
                rows
            })
            .context("start the store sampling thread")?;
        Ok(Self { done, thread })
    }

    /// One doctor row per store that exists, then one per rejected `doctor.extraStores` row.
    pub(crate) async fn finish(self) -> Vec<Check> {
        self.done.cancelled().await;
        match self.thread.join() {
            Ok(rows) => rows,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

/// The stores in print order, and a failed row for each `doctor.extraStores` row that is not sampled.
fn stores(setup: &Setup) -> Result<(Vec<Store>, Vec<Check>)> {
    let settings = &setup.global_only.settings;
    let agent_dir = &setup.agent_dir;
    let doctor = settings.get::<DoctorSettings>();
    let sqlite = archive_path(
        agent_dir,
        settings
            .get::<SessionSearchSettings>()
            .archive_path
            .as_deref(),
    )?;
    let metrics_db = setup
        .index_location()
        .path()
        .unwrap_or_else(|_| agent_dir.join("metrics.sqlite"));
    let workspace_dir = &settings.get::<LanesSettings>().workspace_dir;
    let lanes = if workspace_dir.is_empty() {
        agent_dir.join("lanes")
    } else {
        agent_dir.join(workspace_dir)
    };
    let mut stores = vec![
        // sessions_root(None) honours the sessionDir setting and env override: the tree in use.
        Store::tree("transcripts", setup.sessions_root(None)?).capped(
            Cap::gib(settings.get::<SessionsSettings>().max_bytes_gb),
            "sessions compression (store_caps) compresses oldest transcripts until under sessions.maxBytesGb; it never deletes",
        ),
        Store {
            name: "sessions_db".into(),
            path: sqlite,
            measure: Measure::Sqlite,
            cap: Cap::Bytes(doctor.sessions_db_max_gb.saturating_mul(GIB)),
            over_cap_fix: Some(
                "archive vacuum owned by frank-archive cuts (sessions.vacuumAfterPrune after a prune) reclaims the session db"
                    .into(),
            ),
        },
        // The metrics_db row judges this cap.
        Store {
            name: "metrics".into(),
            path: metrics_db,
            measure: Measure::Sqlite,
            cap: match settings.get::<MetricsSettings>().max_db_bytes {
                0 => Cap::None,
                bytes => Cap::Bytes(bytes),
            },
            over_cap_fix: None,
        },
        Store::tree("land_state", gate::root(settings, agent_dir)?),
    ];
    let gate_settings = setup.loaded.settings.get::<GateSettings>();
    let scratch_root = gate_settings.scratch_root.trim();
    // Pushed last, after the extra stores: its walk is the slow one.
    let scratch = if scratch_root.is_empty() {
        None
    } else {
        Some(
            Store::tree(
                "scratch_root",
                resolve_under(agent_dir, scratch_root, "", "gate.scratchRoot")?,
            )
            .capped(
                Cap::gib(gate_settings.scratch_root_max_gb),
                "the scratch script removes the oldest units past gate.scratchRootMaxGb",
            ),
        )
    };
    stores.push(Store::tree("lanes_workspace", lanes).capped(
        Cap::gib(doctor.lanes_max_gb),
        "delete settled lanes, keeping the newest 40, or raise doctor.lanesMaxGb",
    ));
    stores.push(Store::tree("agent_data", agent_dir.join("data")));
    // With no gate.home the home is the agent dir's parent, which for a scratch agent dir made
    // directly in /tmp would be all of /tmp.
    let home = if settings.get::<GateSettings>().home.trim().is_empty()
        && agent_dir.file_name().is_none_or(|name| name != "agent")
    {
        agent_dir.clone()
    } else {
        gate::home(settings, agent_dir)?
    };
    stores.push(Store::tree("agent_home", home));

    let mut rejected = Vec::new();
    for extra in &setup.loaded.settings.get::<DoctorSettings>().extra_stores {
        let reason = if extra.name.is_empty() {
            format!("a row for {} has an empty name", extra.path)
        } else if extra.name.contains(['\t', '\n', '\r']) {
            format!("name {:?} holds a tab or newline", extra.name)
        } else if stores
            .iter()
            .chain(&scratch)
            .any(|store| store.name == extra.name.as_str())
        {
            format!("name {} repeats an earlier store's name", extra.name)
        } else {
            stores.push(Store {
                name: extra.name.clone().into(),
                path: expand_tilde(&extra.path)?,
                measure: Measure::Tree,
                cap: extra
                    .max_gb
                    .map_or(Cap::None, |max| Cap::Bytes(max.saturating_mul(GIB))),
                over_cap_fix: Some(
                    format!(
                        "trim {}, or raise its maxGb in doctor.extraStores",
                        extra.path
                    )
                    .into(),
                ),
            });
            continue;
        };
        rejected.push(Check::fail(
            "doctor.extraStores",
            reason,
            "give each [[doctor.extraStores]] row its own name",
        ));
    }
    stores.extend(scratch);
    Ok((stores, rejected))
}

/// Measures the stores that exist, records their samples and builds their rows. A directory store
/// sampled less than `walk_hours` ago is not walked: its row reuses that sample.
fn sample(mut stores: Vec<Store>, data: &Path, walk_hours: u64) -> Vec<Check> {
    stores.retain(|store| store.path.exists());
    let tsv = data.join("store-sizes.tsv");
    // An unreadable history reuses nothing; the read below reports it.
    let before = history(&tsv).unwrap_or_default();
    let reused: Vec<Option<(u64, NaiveDateTime)>> = {
        let samples: Vec<Sample> = before.lines().filter_map(parse_sample).collect();
        let started = Local::now().naive_local();
        stores
            .iter()
            .map(|store| match store.measure {
                Measure::Tree => fresh(&samples, store, started, walk_hours)
                    .map(|sample| (sample.bytes, sample.ts)),
                Measure::Sqlite => None,
            })
            .collect()
    };
    let roots: Vec<PathBuf> = stores
        .iter()
        .zip(&reused)
        .filter(|(store, reused)| matches!(store.measure, Measure::Tree) && reused.is_none())
        .map(|(store, _)| store.path.clone())
        .collect();
    let mut trees = tree_bytes(&roots).into_iter();
    // Each store's bytes, and when they were sampled if not by this run.
    let sized: Vec<(&Store, u64, Option<NaiveDateTime>)> = stores
        .iter()
        .zip(reused)
        .map(|(store, reused)| match (reused, store.measure) {
            (Some((bytes, ts)), _) => (store, bytes, Some(ts)),
            (None, Measure::Tree) => (store, trees.next().unwrap_or(0), None),
            (None, Measure::Sqlite) => (store, sqlite_bytes(&store.path), None),
        })
        .collect();
    let measured: Vec<(&Store, u64)> = sized
        .iter()
        .filter(|(_, _, sampled)| sampled.is_none())
        .map(|&(store, bytes, _)| (store, bytes))
        .collect();

    // Read again after the walk, so the read-modify-write window stays short and rows written
    // meanwhile are kept.
    let now = Local::now().naive_local();
    // An unreadable sample file is never overwritten: its history is kept and the rows say why.
    let (previous, unreadable) = match history(&tsv) {
        Ok(text) => (text, None),
        Err(err) => (
            String::new(),
            Some(format!("read {}: {err}", tsv.display())),
        ),
    };
    let history_unreadable = unreadable.is_some();
    let failure = unreadable.or_else(|| {
        write_sample(data, &tsv, &updated_history(&previous, now, &measured))
            .err()
            .map(|err| format!("{err:#}"))
    });
    let samples: Vec<Sample> = previous.lines().filter_map(parse_sample).collect();
    sized
        .into_iter()
        .map(|(store, bytes, sampled)| {
            let (day, week) = if history_unreadable {
                ("unknown".to_string(), "unknown".to_string())
            } else {
                // From a reused sample's own time, so it is never its own baseline.
                let (day, week) = changes(&samples, store, bytes, sampled.unwrap_or(now));
                (change_label(day), change_label(week))
            };
            let sampled = sampled.map_or_else(String::new, |ts| {
                let format = if ts.date() == now.date() {
                    "%H:%M"
                } else {
                    "%Y-%m-%d %H:%M"
                };
                format!(", sampled {}", ts.format(format))
            });
            let detail = format!(
                "{} {bytes} bytes ({:.1} GiB{sampled}), 24h {day}, 7d {week}, {}",
                store.path.display(),
                bytes as f64 / GIB as f64,
                store.cap.label()
            );
            match (&failure, &store.over_cap_fix) {
                (Some(reason), _) => Check::fail(
                    store.name.clone(),
                    format!("{detail}; growth sample not recorded: {reason}"),
                    format!("make {} readable and writable", data.display()),
                ),
                (None, Some(fix)) if store.over_cap(bytes) => {
                    Check::fail(store.name.clone(), detail, fix.clone())
                }
                (None, _) => Check::pass(store.name.clone(), detail),
            }
        })
        .collect()
}

/// The sample file's text. A missing file is an empty history; any other read error is returned.
fn history(tsv: &Path) -> std::io::Result<String> {
    match fs::read_to_string(tsv) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err),
    }
}

fn write_sample(data: &Path, tsv: &Path, file: &str) -> Result<()> {
    frank_fs::durable_write::create_private_dir(data)
        .with_context(|| format!("create {}", data.display()))?;
    durable_write(tsv, file.as_bytes()).with_context(|| format!("write {}", tsv.display()))
}

struct Sample<'a> {
    ts: NaiveDateTime,
    store: &'a str,
    path: &'a str,
    bytes: u64,
    measure: &'a str,
}

/// `None` for the header and any line that does not parse.
fn parse_sample(line: &str) -> Option<Sample<'_>> {
    let mut cols = line.split('\t');
    let ts = NaiveDateTime::parse_from_str(cols.next()?, TS_FORMAT).ok()?;
    let store = cols.next()?;
    let path = cols.next()?;
    let bytes = cols.next()?.parse().ok()?;
    let measure = cols.next().unwrap_or("");
    Some(Sample {
        ts,
        store,
        path,
        bytes,
        measure,
    })
}

/// The newest sample of this store, path and measure that is less than `max_hours` old at `now`.
/// `None` when that newest one is over the cap the row judges: the store is walked again.
fn fresh<'s, 'a>(
    samples: &'s [Sample<'a>],
    store: &Store,
    now: NaiveDateTime,
    max_hours: u64,
) -> Option<&'s Sample<'a>> {
    let path = store.path.to_string_lossy();
    let max_secs = max_hours.saturating_mul(3600);
    samples
        .iter()
        .filter(|s| s.store == store.name && s.path == path && s.measure == store.measure.column())
        .filter(|s| u64::try_from((now - s.ts).num_seconds()).is_ok_and(|age| age < max_secs))
        .max_by_key(|s| s.ts)
        .filter(|s| !store.over_cap(s.bytes))
}

/// The new sample file: `previous` with samples older than a day thinned to the last per store,
/// measure and calendar day, then one row per `rows` entry. Unparseable lines are kept.
fn updated_history(previous: &str, now: NaiveDateTime, rows: &[(&Store, u64)]) -> String {
    let lines: Vec<&str> = previous.lines().collect();
    let cutoff = now - DAY;
    let mut seen = HashSet::new();
    let mut keep = vec![true; lines.len()];
    for (line, keep) in lines.iter().zip(&mut keep).rev() {
        if let Some(sample) = parse_sample(line)
            && sample.ts < cutoff
        {
            *keep = seen.insert((sample.store, sample.measure, sample.ts.date()));
        }
    }
    let mut file = String::with_capacity(previous.len() + HEADER.len());
    if lines.is_empty() {
        file.push_str(HEADER);
        file.push('\n');
    }
    for (index, (line, keep)) in lines.into_iter().zip(keep).enumerate() {
        if keep {
            file.push_str(if index == 0 && line == LEGACY_HEADER {
                HEADER
            } else {
                line
            });
            file.push('\n');
        }
    }
    let ts = now.format(TS_FORMAT).to_string();
    for (store, bytes) in rows {
        file.push_str(&format!(
            "{ts}\t{}\t{}\t{bytes}",
            store.name,
            store.path.display()
        ));
        let measure = store.measure.column();
        if !measure.is_empty() {
            file.push('\t');
            file.push_str(measure);
        }
        file.push('\n');
    }
    file
}

/// The store's change over 24 h and over 7 d; `None` when no sample is close enough to that age.
fn changes(
    samples: &[Sample<'_>],
    store: &Store,
    bytes: u64,
    now: NaiveDateTime,
) -> (Option<i64>, Option<i64>) {
    let since = |window: TimeDelta, tolerance: TimeDelta| {
        let target = now - window;
        samples
            .iter()
            .filter(|s| s.store == store.name && s.measure == store.measure.column())
            .min_by_key(|s| (s.ts - target).abs())
            .filter(|s| (s.ts - target).abs() <= tolerance)
            .map(|s| bytes as i64 - s.bytes as i64)
    };
    (since(DAY, DAY_TOLERANCE), since(WEEK, WEEK_TOLERANCE))
}

fn change_label(change: Option<i64>) -> String {
    match change {
        None => "n/a".to_string(),
        Some(bytes) => format!("{:+.2} GiB", bytes as f64 / GIB as f64),
    }
}

/// Directories left to read, shared by the walk's threads.
struct Queue {
    jobs: Vec<(PathBuf, usize)>,
    /// Jobs queued or being read; the walk ends when none is left.
    pending: usize,
}

struct Walk<'a> {
    /// The canonical directory roots, each owning the files under it that no nested root owns.
    owners: HashMap<&'a Path, usize>,
    queue: Mutex<Queue>,
    ready: Condvar,
    /// (owner, device, inode) of the hard-linked files already counted.
    linked: Mutex<HashSet<(usize, u64, u64)>>,
}

impl Walk<'_> {
    /// Reads directories until none is pending, and returns this thread's bytes per owner.
    fn work(&self) -> Vec<u64> {
        let mut tally = vec![0u64; self.owners.len()];
        let mut found = Vec::new();
        loop {
            let (dir, owner) = {
                let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if let Some(job) = queue.jobs.pop() {
                        break job;
                    }
                    if queue.pending == 0 {
                        return tally;
                    }
                    queue = self
                        .ready
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            self.read(&dir, owner, &mut tally, &mut found);
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.pending += found.len();
            queue.pending -= 1;
            let wake = !found.is_empty() || queue.pending == 0;
            queue.jobs.append(&mut found);
            drop(queue);
            if wake {
                self.ready.notify_all();
            }
        }
    }

    /// Adds `dir`'s files to `tally` and its subdirectories to `found`. Unreadable entries are
    /// skipped, and symlinks are neither entered nor counted.
    fn read(&self, dir: &Path, owner: usize, tally: &mut [u64], found: &mut Vec<(PathBuf, usize)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                let owner = self.owners.get(path.as_path()).copied().unwrap_or(owner);
                found.push((path, owner));
            } else if !kind.is_symlink() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_file()
                    && meta.nlink() > 1
                    && !self
                        .linked
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert((owner, meta.dev(), meta.ino()))
                {
                    continue;
                }
                tally[owner] += meta.len();
            }
        }
    }
}

/// The bytes under each root, in `roots` order, from one parallel walk, since the stores nest.
/// A root may be a symlink or a file; a missing one is 0.
fn tree_bytes(roots: &[PathBuf]) -> Vec<u64> {
    let canonical: Vec<PathBuf> = roots
        .iter()
        .map(|root| fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
        .collect();
    let mut owners: HashMap<&Path, usize> = HashMap::new();
    let mut dirs: Vec<&Path> = Vec::new();
    for root in &canonical {
        if root.is_dir() && !owners.contains_key(root.as_path()) {
            owners.insert(root, dirs.len());
            dirs.push(root);
        }
    }
    // A root inside another one is reached by that one's walk.
    let jobs: Vec<(PathBuf, usize)> = dirs
        .iter()
        .enumerate()
        .filter(|(_, dir)| !dir.ancestors().skip(1).any(|up| owners.contains_key(up)))
        .map(|(owner, dir)| (dir.to_path_buf(), owner))
        .collect();
    let walk = Walk {
        owners,
        queue: Mutex::new(Queue {
            pending: jobs.len(),
            jobs,
        }),
        ready: Condvar::new(),
        linked: Mutex::new(HashSet::new()),
    };
    let threads = thread::available_parallelism().map_or(1, usize::from);
    let mut own = vec![0u64; dirs.len()];
    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(|| walk.work())).collect();
        for worker in workers {
            match worker.join() {
                Ok(tally) => own.iter_mut().zip(tally).for_each(|(sum, add)| *sum += add),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    canonical
        .iter()
        .map(|root| {
            if walk.owners.contains_key(root.as_path()) {
                dirs.iter()
                    .zip(&own)
                    .filter(|(dir, _)| dir.starts_with(root))
                    .map(|(_, bytes)| bytes)
                    .sum()
            } else {
                fs::symlink_metadata(root)
                    .ok()
                    .filter(|meta| meta.is_file())
                    .map_or(0, |meta| meta.len())
            }
        })
        .collect()
}

/// The sqlite file plus its `-wal` and `-shm` sidecars, the bytes on disk for the database.
fn sqlite_bytes(path: &Path) -> u64 {
    [
        path.as_os_str().to_owned(),
        suffixed(path, "-wal"),
        suffixed(path, "-shm"),
    ]
    .iter()
    .map(|file| fs::metadata(file).map_or(0, |meta| meta.len()))
    .sum()
}

fn suffixed(path: &Path, suffix: &str) -> OsString {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name
}
