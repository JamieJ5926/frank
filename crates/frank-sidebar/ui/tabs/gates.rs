use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
    thread,
    time::{Duration, SystemTime},
};

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::ui::{config, kit};

#[derive(Clone, Default)]
struct GateResult {
    ts: String,
    worktree: String,
    head: String,
    merged: String,
    host: String,
    exit: String,
    summary: String,
    log: String,
}

#[derive(Clone, Debug)]
pub struct HostProbe {
    pub name: String,
    pub state: &'static str,
    pub load: Option<u32>,
    pub cores: Option<u32>,
    pub held: u32,
}

struct Slot {
    name: String,
    state: &'static str,
    pid: Option<String>,
    epoch: Option<String>,
}

#[derive(Default)]
struct Snapshot {
    hosts: Vec<HostProbe>,
    slots: Vec<Slot>,
    slots_found: bool,
    lock: Option<(String, String)>,
    results: BTreeMap<String, GateResult>,
    results_found: bool,
    loaded: bool,
    config_error: Option<String>,
}

fn read_results(path: &Path) -> (BTreeMap<String, GateResult>, bool) {
    const MAX_RESULTS_BYTES: u64 = 1024 * 1024;
    let Ok(file) = fs::File::open(path) else {
        return (BTreeMap::new(), false);
    };
    let mut contents = String::new();
    if file.take(MAX_RESULTS_BYTES).read_to_string(&mut contents).is_err() {
        return (BTreeMap::new(), false);
    }
    let mut newest = BTreeMap::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() < 8 || fields[0] == "ts" {
            continue;
        }
        let result = GateResult {
            ts: fields[0].to_owned(),
            worktree: fields[1].to_owned(),
            head: fields[2].to_owned(),
            merged: fields[3].to_owned(),
            host: fields[4].to_owned(),
            exit: fields[5].to_owned(),
            summary: fields[6].to_owned(),
            log: fields[7].to_owned(),
        };
        insert_newest(&mut newest, result);
    }
    (newest, true)
}

fn insert_newest(newest: &mut BTreeMap<String, GateResult>, result: GateResult) {
    if newest
        .get(&result.host)
        .is_none_or(|old| result.ts > old.ts)
    {
        newest.insert(result.host.clone(), result);
    }
}

fn read_receipt(path: &Path) -> Option<GateResult> {
    const MAX_RECEIPT_BYTES: u64 = 1024 * 1024;
    let mut contents = String::new();
    fs::File::open(path).ok()?.take(MAX_RECEIPT_BYTES).read_to_string(&mut contents).ok()?;
    let mut head = String::new();
    let mut host = String::new();
    let mut worktree = String::new();
    let mut exit = String::new();
    let mut summary = String::new();
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("frank-gate-remote: sha ") { head = value.to_owned(); }
        if let Some(value) = line.strip_prefix("frank-gate: host ") { host = value.to_owned(); }
        if let Some(rest) = line.strip_prefix("frank-gate: ")
            && let Some((tree, _)) = rest.split_once(" | cargo test ") {
                worktree = tree.to_owned();
                summary = rest.to_owned();
            }
        if let Some(value) = line.strip_prefix("frank-gate: exit ") { exit = value.to_owned(); }
    }
    if host.is_empty() || exit.is_empty() { return None; }
    if worktree.is_empty() {
        if host == "local" { return None; }
        worktree = "unknown".to_owned();
    }
    if head.is_empty() { head = "unknown".to_owned(); }
    let filename = path.file_name()?.to_string_lossy();
    let timestamp = filename.split('-').find(|part| {
        part.len() == 15 && part.as_bytes().get(8) == Some(&b'T')
            && part.bytes().enumerate().all(|(index, byte)| index == 8 || byte.is_ascii_digit())
    }).unwrap_or("unknown");
    Some(GateResult {
        ts: timestamp.to_owned(), worktree, head, merged: "unknown".to_owned(), host,
        exit, summary, log: path.display().to_string(),
    })
}

fn read_receipt_dirs(dirs: &[&Path]) -> BTreeMap<String, GateResult> {
    read_receipt_dirs_counted(dirs, || {})
}

fn read_receipt_dirs_counted(dirs: &[&Path], mut on_parse: impl FnMut()) -> BTreeMap<String, GateResult> {
    let mut candidates = Vec::new();
    for dir in dirs {
        let Ok(files) = fs::read_dir(dir) else { continue; };
        for entry in files.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|extension| extension == "log") { continue; }
            let Ok(metadata) = entry.metadata() else { continue; };
            let Ok(mtime) = metadata.modified() else { continue; };
            candidates.push((mtime, metadata.len(), path));
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    let mut newest: BTreeMap<String, GateResult> = BTreeMap::new();
    for (mtime, size, path) in candidates {
        let cached = RECEIPT_CACHE.get_or_init(|| Mutex::new(BTreeMap::new())).lock().ok()
            .and_then(|cache| cache.get(&path).filter(|(old_mtime, old_size, _)| *old_mtime == mtime && *old_size == size).map(|(_, _, result)| result.clone()));
        let result = if let Some(result) = cached {
            Some(result)
        } else {
            on_parse();
            read_receipt(&path)
        };
        let Some(result) = result else { continue; };
        let host_known = newest.contains_key(&result.host);
        if !host_known && newest.len() >= 200 {
            continue;
        }
        if let Ok(mut cache) = RECEIPT_CACHE.get_or_init(|| Mutex::new(BTreeMap::new())).lock() {
            cache.insert(path, (mtime, size, result.clone()));
        }
        insert_newest(&mut newest, result);
    }
    newest
}

fn home_path(relative: &str) -> PathBuf {
    PathBuf::from(env::var_os("HOME").unwrap_or_else(|| ".".into())).join(relative)
}

fn remote_receipt_root() -> PathBuf {
    config::gate_receipt_root()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path(".omp/scripts/frank-remote-receipts"))
}

fn newest_result_source(root: &Path) -> PathBuf {
    let local_receipts = root.join("receipts");
    if local_receipts.is_dir() { return local_receipts; }
    let remote_receipts = remote_receipt_root();
    if remote_receipts.is_dir() { return remote_receipts; }
    let root_results = root.join("gate-results.tsv");
    if root_results.is_file() { return root_results; }
    let archive = home_path(".omp/reviews/orchestrate/example-store");
    let archived_results = archive.join("gate-results.tsv");
    if archived_results.is_file() { return archived_results; }
    archive
}
fn read_result_source(root: &Path) -> (BTreeMap<String, GateResult>, bool) {
    let source = newest_result_source(root);
    if source.is_dir() {
        let archive = home_path(".omp/reviews/orchestrate/example-store");
        return (read_receipt_dirs(&[&source, &archive]), true);
    }
    read_results(&source)
}
/// Signal 0 sends nothing: it asks whether the pid exists. EPERM means it exists under another user.
/// Pid 0 and negative pids are refused, since `kill` would address a process group, not one process.
fn pid_is_live(pid: &str) -> bool {
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 is an existence check; no signal is delivered.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn parse_owner(value: &str) -> (Option<String>, Option<String>) {
    let (pid, epoch) = value.trim().split_once(':').unwrap_or((value.trim(), ""));
    if pid.is_empty() {
        (None, None)
    } else {
        (
            Some(pid.to_owned()),
            (!epoch.is_empty()).then(|| epoch.to_owned()),
        )
    }
}

fn local_slots(root: &Path) -> (Vec<Slot>, bool) {
    let dir = config::gate_slot_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(".local-slots"));
    let Ok(entries) = fs::read_dir(&dir) else {
        return (Vec::new(), false);
    };
    let capacity = config::gate_slots()
        .unwrap_or(3)
        .min(64);
    // Deterministic capped list: sort slot names first, then take capacity,
    // so the displayed slots are always the lexicographically lowest names.
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("slot-"))
        .collect();
    names.sort();
    let mut slots = Vec::new();
    for name in names.into_iter().take(capacity) {
        let target = fs::read_link(dir.join(&name))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let owner = target.as_deref().map(parse_owner).unwrap_or((None, None));
        let valid_pid = owner
            .0
            .as_deref()
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        let live = owner.0.as_deref().is_some_and(pid_is_live);
        slots.push(Slot {
            name,
            state: if live {
                "busy"
            } else if valid_pid {
                "free"
            } else {
                "unknown"
            },
            pid: if live { owner.0 } else { None },
            epoch: if live { owner.1 } else { None },
        });
    }
    (slots, true)
}

fn lock_owner(root: &Path) -> Option<(String, String)> {
    const MAX_LOCK_BYTES: u64 = 256;
    let mut contents = String::new();
    fs::File::open(root.join(".gate.lock"))
        .ok()?
        .take(MAX_LOCK_BYTES)
        .read_to_string(&mut contents)
        .ok()?;
    let (pid, epoch) = parse_owner(&contents);
    let pid = pid?;
    if pid_is_live(&pid) {
        Some((pid, epoch.unwrap_or_default()))
    } else {
        None
    }
}

/// Slot count per host, matching frank-gate.sh:80-85.
pub(crate) const HOST_SLOT_COUNT: usize = 3;

/// Probe one gate host the way frank-gate.sh classifies a free slot
/// (frank-gate.sh:82-97). The remote prints its load, core count and one `H`
/// per held box-slot lock; `parse_probe` turns that into free, busy or down.
fn probe_host(host: &str, lock_root: &Path) -> HostProbe {
    let locks: Vec<String> = (0..HOST_SLOT_COUNT)
        .map(|index| format!("{}/box-slot-{index}.lock", lock_root.display()))
        .collect();
    let locks = locks.join(" ");
    let flock_cmd = "flock";
    let remote_script = format!(
        "PATH=/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin; export PATH; \
         l=$(cut -d. -f1 /proc/loadavg 2>/dev/null || sysctl -n vm.loadavg | cut -d' ' -f2 | cut -d. -f1); \
         n=$(nproc 2>/dev/null || sysctl -n hw.ncpu); \
         printf '%s %s ' \"$l\" \"$n\"; \
         for lock in {locks}; do \
           if [ -e \"$lock\" ] && ! {flock_cmd} -n \"$lock\" -c true >/dev/null 2>&1; then printf H; fi; \
         done",
    );
    // ConnectTimeout only bounds the handshake, not the whole query, so the
    // worker polls with a total deadline and kills on expiry.
    const PROBE_DEADLINE: Duration = Duration::from_secs(8);
    let Ok(mut child) = std::process::Command::new("ssh")
        .args([
            "-o", "BatchMode=yes",
            "-o", "ConnectTimeout=5",
            host,
            &remote_script,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return down(host);
    };
    let deadline = std::time::Instant::now() + PROBE_DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut stdout_bytes = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_end(&mut stdout_bytes);
    }
    match status {
        Some(status) if status.success() => parse_probe(host, &stdout_bytes),
        _ => down(host),
    }
}

fn down(host: &str) -> HostProbe {
    HostProbe { name: host.to_owned(), state: "down", load: None, cores: None, held: 0 }
}

/// Busy when load is at or above the core count or every box-slot lock is held.
fn parse_probe(host: &str, stdout: &[u8]) -> HostProbe {
    let text = String::from_utf8_lossy(stdout);
    let mut fields = text.split_whitespace();
    let load = fields.next().and_then(|value| value.parse::<u32>().ok());
    let Some(cores) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
        return down(host);
    };
    let held = fields.next().map_or(0, |marks| marks.matches('H').count() as u32);
    let saturated = load.is_some_and(|load| load >= cores);
    let state = if saturated || held >= HOST_SLOT_COUNT as u32 { "busy" } else { "free" };
    HostProbe { name: host.to_owned(), state, load, cores: Some(cores), held }
}
/// One probe per gate device in paths.toml, with its lock dir under that device's remote_root.
fn gate_probes() -> Result<Vec<HostProbe>, String> {
    Ok(crate::gate_devices::gate_devices()?
        .iter()
        .map(|device| probe_host(&device.name, &device.remote_root.join(".gate-locks")))
        .collect())
}

/// Probes of every gate host from the Gates worker's cache, for the Units board.
/// The worker probes while Gates or Units is visible and the
/// first call starts it. Empty until its first probe lands. No ssh on this path.
/// A paths.toml error is returned, not an empty host list.
pub fn host_probes() -> Result<Vec<HostProbe>, String> {
    let root = resolve_gate_root(config::gate_root().as_deref());
    let snapshot = cached_snapshot(root);
    let cache = snapshot.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    match &cache.config_error {
        Some(error) => Err(error.clone()),
        None => Ok(cache.hosts.clone()),
    }
}
fn refresh_if_visible<T>(visible: bool, load: impl FnOnce() -> T) -> Option<T> {
    visible.then(load)
}

/// Directory mtime plus every receipt mtime. Watching only the
/// lexicographically last name misses an edit to any other receipt.
fn source_fingerprint(path: &Path) -> Option<SystemTime> {
    if path.is_dir() {
        let directory_mtime = fs::metadata(path).ok()?.modified().ok();
        let newest_entry_mtime = fs::read_dir(path)
            .ok()?
            .flatten()
            .filter_map(|entry| entry.metadata().ok()?.modified().ok())
            .max();
        directory_mtime.max(newest_entry_mtime)
    } else {
        fs::metadata(path).ok()?.modified().ok()
    }
}
type ReceiptCache = BTreeMap<PathBuf, (SystemTime, u64, GateResult)>;
static RECEIPT_CACHE: OnceLock<Mutex<ReceiptCache>> = OnceLock::new();

type SharedSnapshot = Arc<RwLock<Snapshot>>;
static CACHES: OnceLock<Mutex<BTreeMap<PathBuf, SharedSnapshot>>> = OnceLock::new();

fn cached_snapshot(root: PathBuf) -> SharedSnapshot {
    let caches = CACHES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut caches = caches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(snapshot) = caches.get(&root) {
        return Arc::clone(snapshot);
    }

    let snapshot = Arc::new(RwLock::new(Snapshot::default()));
    caches.insert(root.clone(), Arc::clone(&snapshot));
    let worker_snapshot = Arc::clone(&snapshot);
    thread::spawn(move || {
        let mut tick = 0usize;
        let mut hosts: Vec<HostProbe> = Vec::new();
        let mut host_error: Option<String> = None;
        let mut results_mtime: Option<SystemTime> = None;
        let mut results_initialized = false;
        let mut results_source_path: Option<PathBuf> = None;
        loop {
            crate::ui::tab_gate::wait_any_visible(&["Gates", "Units"]);
            if tick.is_multiple_of(5) {
                match gate_probes() {
                    Ok(found) => {
                        hosts = found;
                        host_error = None;
                    }
                    Err(error) => {
                        hosts = Vec::new();
                        host_error = Some(error);
                    }
                }
            }
            tick += 1;
            let (slots, slots_found) = local_slots(&root);
            let lock = lock_owner(&root);
            if let Some((results, results_found)) = refresh_if_visible(
                // The Units tab's Gates block reads the same results, so either tab refreshes them.
                crate::ui::tab_gate::is_visible("Gates") || crate::ui::tab_gate::is_visible("Units"),
                || {
                    let source_path = newest_result_source(&root);
                    let mtime = source_fingerprint(&source_path);
                    if !results_initialized || mtime != results_mtime || results_source_path.as_ref() != Some(&source_path) {
                        let (results, results_found) = read_result_source(&root);
                        results_mtime = mtime;
                        results_initialized = true;
                        results_source_path = Some(source_path);
                        Some((results, results_found))
                    } else {
                        None
                    }
                },
            ).flatten() {
                let mut cache = worker_snapshot.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.results = results;
                cache.results_found = results_found;
            }
            {
                let mut cache = worker_snapshot.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.hosts = hosts.clone();
                cache.config_error = host_error.clone();
                cache.slots = slots;
                cache.slots_found = slots_found;
                cache.lock = lock;
                cache.loaded = true;
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
    snapshot
}

fn text(value: impl Into<String>, color: ratatui::style::Color) -> Span<'static> {
    Span::styled(value.into(), ratatui::style::Style::default().fg(color))
}

/// Mockup colours: a gate run that exited 0 is green, any other exit red, and a run with no exit line dim.
const GATE_PASS: ratatui::style::Color = ratatui::style::Color::Rgb(135, 215, 135);
const GATE_FAIL: ratatui::style::Color = ratatui::style::Color::Rgb(255, 95, 95);

/// One gate result in the mockup's format: `{ts} · {worktree} · {head} · merged {n} · exit {x} · {summary}`.
fn result_line(r: &GateResult, width: usize) -> Line<'static> {
    let exit_color = if r.exit.is_empty() {
        kit::DIM
    } else if r.exit == "0" {
        GATE_PASS
    } else {
        GATE_FAIL
    };
    Line::from(text(
        kit::clip(
            &format!(
                "  {} · {} · {} · merged {} · exit {} · {}",
                r.ts, r.worktree, r.head, r.merged, r.exit, r.summary
            ),
            width,
        ),
        exit_color,
    ))
}

fn log_line(r: &GateResult, width: usize) -> Line<'static> {
    Line::from(text(kit::clip(&format!("  log: {}", r.log), width), kit::DIM))
}

fn result_lines(result: Option<&GateResult>, width: usize) -> Vec<Line<'static>> {
    let Some(r) = result else {
        return vec![Line::from(text("  gate results: no recorded run", kit::DIM))];
    };
    vec![result_line(r, width), log_line(r, width)]
}

fn resolve_gate_root(env_value: Option<&std::ffi::OsStr>) -> PathBuf {
    env_value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path(".omp/wt/.cargo-target-frank"))
}

pub fn warm() {
    let root = resolve_gate_root(config::gate_root().as_deref());
    let _ = cached_snapshot(root);
}

/// The Gates tab: every block in Frank's order, the fleet's results with their log lines.
pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let mut lines = vec![
        kit::section_header("Gates", width, "slots · latest gate results"),
        Line::default(),
    ];
    with_cache(|cache| {
        if !cache.loaded {
            lines.push(Line::from(text("  loading gates…", kit::DIM)));
            return;
        }
        lines.extend(host_lines(cache));
        lines.push(Line::default());
        lines.extend(local_lines(cache));
        lines.push(slot_bar(cache, width));
        lines.push(Line::default());
        lines.extend(fleet_lines(cache, width));
    });
    frame.render_widget(
        Paragraph::new(lines.into_iter().take(height).collect::<Vec<_>>()),
        area,
    );
}

/// Runs `paint` on the cached gate state of the configured gate root.
fn with_cache<T>(paint: impl FnOnce(&Snapshot) -> T) -> T {
    let snapshot = cached_snapshot(resolve_gate_root(config::gate_root().as_deref()));
    let cache = snapshot
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    paint(&cache)
}

fn host_lines(cache: &Snapshot) -> Vec<Line<'static>> {
    cache
        .hosts
        .iter()
        .map(|host| {
            let dot = match host.state {
                "free" => kit::state_dot("done"),
                "busy" => kit::state_dot("run"),
                _ => text("×", kit::DIM),
            };
            Line::from(vec![
                dot,
                text(format!(" {} · {}", host.name, host.state), kit::device_color(&host.name)),
            ])
        })
        .collect()
}

/// The LOCAL summary, the queue note, the gate lock and one row per slot.
fn local_lines(cache: &Snapshot) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !cache.slots_found {
        lines.push(Line::from(text("LOCAL · .local-slots directory unavailable", kit::DIM)));
    } else {
        let busy = cache
            .slots
            .iter()
            .filter(|slot| slot.state == "busy")
            .count();
        let free = cache
            .slots
            .iter()
            .filter(|slot| slot.state == "free")
            .count();
        let unknown = cache
            .slots
            .iter()
            .filter(|slot| slot.state == "unknown")
            .count();
        lines.push(Line::from(vec![
            text("LOCAL  ", kit::INFO),
            text(
                format!("{busy} busy"),
                kit::heat_color(if busy == 0 { 0.0 } else { 0.8 }),
            ),
            text(
                format!(" · {free} free · {unknown} unknown · {} slots", cache.slots.len()),
                kit::DIM,
            ),
        ]));
    }
    lines.push(Line::from(text(
        "queue unavailable · source frank-gate.sh queue_len not read by this panel",
        kit::DIM,
    )));
    if let Some((pid, epoch)) = &cache.lock {
        let mut lock_line = vec![
            kit::state_dot("run"),
            text(format!(" .gate.lock · pid {pid}"), kit::INFO),
        ];
        if !epoch.is_empty() {
            lock_line.push(text(format!(" · acquired {epoch}"), kit::DIM));
        }
        lines.push(Line::from(lock_line));
    }
    for slot in &cache.slots {
        let mut parts = vec![
            if slot.state == "busy" {
                kit::state_dot("run")
            } else if slot.state == "free" {
                kit::state_dot("done")
            } else {
                text("?", kit::DIM)
            },
            text(format!(" {} · {}", slot.name, slot.state), kit::INFO),
        ];
        if let Some(pid) = &slot.pid {
            parts.push(text(format!(" · pid {pid}"), kit::DIM));
        }
        if let Some(epoch) = &slot.epoch {
            parts.push(text(format!(" · acquired {epoch}"), kit::DIM));
        }
        lines.push(Line::from(parts));
    }
    lines
}

/// The slot bar: busy slots over the slots and the lock.
fn slot_bar(cache: &Snapshot, width: usize) -> Line<'static> {
    let used = cache
        .slots
        .len()
        .saturating_add(usize::from(cache.lock.is_some()));
    let fraction = if !cache.slots_found || used == 0 {
        0.0
    } else {
        cache.slots.iter().filter(|slot| slot.state == "busy").count() as f64 / used as f64
    };
    kit::bar(fraction, width.min(32), &kit::HEAT)
}

/// The Gates tab's fleet: a heading, then each host's header with its result and log lines.
fn fleet_lines(cache: &Snapshot, width: usize) -> Vec<Line<'static>> {
    let fleet_summary = if cache.results_found {
        format!("{} hosts · newest per host", cache.results.len())
    } else {
        "no gate results recorded yet".to_owned()
    };
    let mut lines = vec![kit::section_header("Gate fleet", width, &fleet_summary)];
    for (host, result) in &cache.results {
        let clipped = kit::clip(
            &format!("▍{host}  {} · {} · {}", result.worktree, result.head, result.ts),
            width,
        );
        let content = clipped.strip_prefix('▍').unwrap_or(&clipped);
        let (visible_host, metadata) = content
            .split_once("  ")
            .unwrap_or((content, ""));
        lines.push(Line::from(vec![
            text("▍", kit::device_color(host)),
            text(visible_host.to_owned(), kit::INFO),
            text(if metadata.is_empty() { String::new() } else { format!("  {metadata}") }, kit::DIM),
        ]));
        lines.extend(result_lines(Some(result), width));
    }
    lines
}

pub fn handle_key(_key: KeyCode) -> bool {
    false
}

