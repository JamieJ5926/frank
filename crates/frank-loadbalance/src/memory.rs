// Source: tools/build-slot.sh@63eda714a56:3338-3608
//! Port of `tools/build-slot.sh`'s remote memory and queue admission rule: the per-command
//! memory booking (`claim_booking`), the peak window (`record_class_peak`), the machine
//! admission test (`remote_admit`), the waiter queue (`memwait_record`, `mem_ahead`) and the
//! queue priority (`claim_prio`).
//!
//! Port note: the caller resolves the donor host bash computes from `book_from_host` and
//! `route_host` at 3371-3373 and passes it as `from_host`; an empty value or the claimed host
//! itself means no donor. `record_peak` takes the already-parsed peak in MiB (a run that
//! printed no peak records nothing, so it does not call `record_peak`). Refusal messages are
//! the exact stderr text without the trailing newline.

use std::fs;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::slots;

/// How long a claim counts as recent for the CPU check: the window of the one-minute load
/// average, which does not yet show the load of a build started inside it.
const LOAD_WINDOW: Duration = Duration::from_secs(60);

const PEAK_LOCK_WAIT_SECS: u64 = 10;
const PEAK_LOCK_POLL_MS: u64 = 5;

/// How long [`record_peak`] waits for another recorder before it records without the lock, and
/// how often it tries. A recorder holds the lock for a few small file operations.
const PEAK_LOCK_WAIT: Duration = Duration::from_secs(PEAK_LOCK_WAIT_SECS);
const PEAK_LOCK_POLL: Duration = Duration::from_millis(PEAK_LOCK_POLL_MS);

/// Bash's `BUILD_PEAK_PERCENTILE`, `BUILD_PEAK_WINDOW` and `BUILD_PEAK_MIN_RECORDS` (3358-3360).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeakPolicy {
    pub percentile: u32,
    pub window: usize,
    pub min_records: usize,
}

impl PeakPolicy {
    /// The booking policy of `tools/build-slot.sh` (`BUILD_PEAK_*`): the 90th percentile of the
    /// last 100 recorded peaks, with `min_records` (`build.peakMinRecords`) as the fewest it needs.
    pub fn with_min_records(min_records: usize) -> Self {
        PeakPolicy {
            percentile: 90,
            window: 100,
            min_records,
        }
    }
}

/// The class whose claim caps at `testMemoryMaxGb`.
pub fn is_test_class(cmd: &str) -> bool {
    matches!(cmd, "cargo_test" | "cargo_nextest")
}

/// The bare command class of a memory key: its first two `_` tokens, which `cmd` (`cargo_<sub>`)
/// and the selectors `mem_key` appends after it both start with (`cargo_build_profile-dist_p-x` is
/// `cargo_build`; `cargo_nextest_run` is `cargo_nextest`, the test class).
fn class_of(key: &str) -> &str {
    match key.match_indices('_').nth(1) {
        Some((at, _)) => &key[..at],
        None => key,
    }
}

/// The memory `claim_booking` books for one claim, in KiB, and the `book_basis` text that
/// explains it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booking {
    pub kib: u64,
    pub basis: String,
}

/// One live claim's `memneed` record on a machine, as the loop at 3434 read it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Claim {
    /// The slot directory's name under the slot directory (bash `$dir/[0-9]*`).
    pub slot: String,
    pub host: String,
    pub kib: u64,
}

/// The CPU admission limit: the load per core, the setting it came from
/// (`build.remote.admitLoadPerCore`, else `build.remote.overflowLoadPerCore`), the jobs one remote build
/// runs (`build.remote.jobs`; 0 is cargo's default of one per core, `None` is unknown), and the host's
/// effective build slot count (`None` when unknown, which keeps the CPU refusal at every load above
/// the limit; with a count the refusal applies only once the host's live claims reach it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuLimit {
    pub load_per_core: f64,
    pub key: &'static str,
    pub claim_jobs: Option<u32>,
    pub slots: Option<u32>,
}

/// The parsed answer of `balance_probe`: `pause`, no usable figures, or the machine's
/// available KiB, total KiB, anonymous KiB already held by live build scopes, and where the
/// answer carries them its one-minute load per core and its core count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Probe {
    Pause,
    Unreachable,
    Figures {
        avail: u64,
        total: u64,
        anon: u64,
        load_per_core: Option<f64>,
        cores: Option<u32>,
    },
}

impl Probe {
    /// Parses `balance_probe`'s answer as `remote_admit` reads it (3435-3457).
    pub fn parse(answer: &str) -> Probe {
        match parse_answer(answer) {
            ParsedAnswer::Pause => Probe::Pause,
            ParsedAnswer::NoAnswer | ParsedAnswer::NoTotal => Probe::Unreachable,
            ParsedAnswer::Figures {
                avail,
                total,
                anon,
                load_per_core,
                cores,
            } => Probe::Figures {
                avail,
                total,
                anon,
                load_per_core,
                cores,
            },
        }
    }
}

/// Every figure `remote_admit` computed (`adm_avail_kb`, `adm_need_kb`, `adm_peak_kb`,
/// `adm_live_kb`, `adm_others_kb`, `adm_used_kb`, `adm_reserve_kb`, `admit_line`,
/// `book_basis`). All memory figures are KiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub avail_kib: u64,
    pub need_kib: u64,
    pub peak_kib: u64,
    pub live_kib: u64,
    pub others_kib: u64,
    pub used_kib: u64,
    pub reserve_kib: u64,
    pub total_kib: u64,
    pub line: String,
    pub basis: String,
}

/// A refused admission: `remote_why` token and the exact stderr text (`echo "..." >&2`),
/// without the trailing newline. `admission` holds the figures when the refusal came after
/// they were computed (over total or low memory), as bash left them set for the waiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub why: &'static str,
    pub message: String,
    pub admission: Option<Admission>,
}

/// `claim_memmax`: the test class takes `test_max_gb` when set, every other claim `max_gb`.
pub fn cap_gib(test_class: bool, max_gb: f64, test_max_gb: Option<f64>) -> f64 {
    if test_class
        && let Some(test) = test_max_gb
    {
        test
    } else {
        max_gb
    }
}

/// `claim_booking`: the nearest-rank `policy.percentile` of the command's last `policy.window`
/// recorded peaks on `host` (`<slot_dir>/memclass/<host>/<cmd>.peaks`, else the max file as one
/// record), or the cap while fewer than `policy.min_records` are recorded; never above the cap.
/// A `cmd` key with no peaks books from its class (see [`class_of`]) on the same machine, so a
/// long selector key is not booked at the cap while its class has peaks.
pub fn booking(
    slot_dir: &Path,
    host: &str,
    cmd: &str,
    from_host: Option<&str>,
    cap_gib: f64,
    policy: &PeakPolicy,
) -> Booking {
    let cap_kib = gib_to_kib(cap_gib);
    let mut rec = slot_dir.join("memclass").join(host).join(cmd);
    let donor = from_host.filter(|from| !from.is_empty() && *from != host);
    let mut recorded_on = None;
    if !readable(&with_suffix(&rec, ".peaks")) && !readable(&rec) {
        if let Some(from) = donor {
            rec = slot_dir.join("memclass").join(from).join(cmd);
            recorded_on = Some(from);
        }
    }
    let peaks_path = with_suffix(&rec, ".peaks");
    let mut recs = if readable(&peaks_path) {
        peaks_from_file(&peaks_path, policy.window)
    } else if readable(&rec) {
        max_file_peak(&rec).into_iter().collect()
    } else {
        Vec::new()
    };
    let mut class_note = String::new();
    let class = class_of(cmd);
    if recs.is_empty() && class != cmd {
        let class_rec = slot_dir.join("memclass").join(host).join(class);
        let class_peaks = with_suffix(&class_rec, ".peaks");
        if readable(&class_peaks) {
            recs = peaks_from_file(&class_peaks, policy.window);
        } else if readable(&class_rec) {
            recs = max_file_peak(&class_rec).into_iter().collect();
        }
        if !recs.is_empty() {
            rec = class_rec;
            recorded_on = None;
            class_note = format!("; key {cmd} has none, booked by its class {class}");
        }
    }
    if recs.is_empty() {
        return Booking {
            kib: cap_kib,
            basis: format!("its cap {} MiB, no peak recorded", cap_kib / 1024),
        };
    }
    recs.sort_unstable();
    let n = recs.len();
    let mib;
    let mut basis;
    if n < policy.min_records {
        mib = *recs.last().expect("records are not empty");
        basis = format!("max of {n} recent peaks, fewer than {}", policy.min_records);
    } else {
        let k = (u64::from(policy.percentile) * n as u64 + 99) / 100;
        mib = if k >= 1 && k as usize <= n {
            recs[(k - 1) as usize]
        } else {
            0
        };
        let all_max = fs::read(&rec)
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .trim_end_matches('\n')
                    .to_owned()
            })
            .unwrap_or_default();
        basis = format!(
            "p{} of {n} recent peaks, window {}, all-time max {all_max} MiB",
            policy.percentile, policy.window
        );
    }
    if let Some(from) = recorded_on {
        basis = format!("{basis}; recorded on {from}, none on {host}");
    }
    basis.push_str(&class_note);
    let mut kib = mib.saturating_mul(1024);
    if kib > cap_kib {
        kib = cap_kib;
    }
    Booking { kib, basis }
}

/// `record_class_peak`: appends `peak_mib` to `<slot_dir>/memclass/<host>/<cmd>.peaks`, keeps
/// the last `window` lines, and raises the all-time max file when the peak beats it.
///
/// The whole update holds `<cmd>.lock`, so recorders in other processes cannot lose each
/// other's peaks; see [`lock_peaks`] for what happens when the lock cannot be had. Both files
/// are replaced by rename, so a reader never sees one half written.
pub fn record_peak(
    slot_dir: &Path,
    host: &str,
    cmd: &str,
    peak_mib: u64,
    window: usize,
) -> io::Result<()> {
    let rec = slot_dir.join("memclass").join(host).join(cmd);
    let peaks = with_suffix(&rec, ".peaks");
    if let Some(parent) = rec.parent() {
        fs::create_dir_all(parent)?;
    }
    let _lock = lock_peaks(&with_suffix(&rec, ".lock"));
    let old = if readable(&rec) {
        fs::read_to_string(&rec)
            .ok()
            .and_then(|content| {
                terminated_first_line(&content)
                    .and_then(|line| parse_digits(line.trim_matches(is_ifs_space)))
            })
            .unwrap_or(0)
    } else {
        0
    };
    if peak_mib > old {
        replace(&rec, format!("{peak_mib}\n").as_bytes())?;
    }
    let mut content = match fs::read(&peaks) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if content.last().is_some_and(|&byte| byte != b'\n') {
        content.push(b'\n');
    }
    content.extend_from_slice(format!("{peak_mib}\n").as_bytes());
    let mut lines: Vec<&[u8]> = content.split(|&byte| byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(window);
    let mut kept = Vec::with_capacity(content.len());
    for line in &lines[start..] {
        kept.extend_from_slice(line);
        kept.push(b'\n');
    }
    replace(&peaks, &kept)
}

/// An exclusive lock on `path`, released when the file is dropped or its process dies. A lock
/// file that cannot be opened or locked, or one still held after [`PEAK_LOCK_WAIT`], gives
/// `None` with a line on stderr: the caller records without it, because a peak that a
/// concurrent recorder may overwrite is better than a hung or lost build result.
fn lock_peaks(path: &Path) -> Option<fs::File> {
    let started = Instant::now();
    let failure = match fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => loop {
            match file.try_lock() {
                Ok(()) => return Some(file),
                Err(fs::TryLockError::WouldBlock) if started.elapsed() < PEAK_LOCK_WAIT => {
                    std::thread::sleep(PEAK_LOCK_POLL);
                }
                Err(error) => break io::Error::from(error),
            }
        },
        Err(error) => error,
    };
    eprintln!(
        "build-slot: recording a memory peak without the lock {}: {failure}",
        path.display()
    );
    None
}

/// Writes `bytes` beside `path` and renames the copy over it.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = with_suffix(path, &format!(".tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// Runs `f` under an exclusive `flock` on `<dir>/<name>`, released when the call ends or the
/// process dies. Retries on `Interrupted`, like `state::update_from`.
pub fn with_dir_lock<T>(dir: &Path, name: &str, f: impl FnOnce() -> T) -> io::Result<T> {
    fs::create_dir_all(dir)?;
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    // SAFETY: the descriptor belongs to `lock`, which stays open across the call.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(f())
}

/// `live_claims`: alive `memneed` records under numeric slot dirs for `host`, excluding `own_slot` and this process (`$$`).
pub fn live_claims(slot_dir: &Path, host: Option<&str>, own_slot: Option<&Path>) -> Vec<Claim> {
    let mut slots = numbered_slots(slot_dir);
    slots.retain(|(_, path)| own_slot != Some(path.as_path()));
    slots.sort_by(|a, b| a.0.cmp(&b.0));
    let current_pid = std::process::id().to_string();
    let mut claims = Vec::new();
    for (slot, path) in slots {
        let memneed = path.join("memneed");
        if !memneed.is_file() {
            continue;
        }
        let Ok(content) = fs::read_to_string(&memneed) else {
            continue;
        };
        let Some(line) = terminated_first_line(&content) else {
            continue;
        };
        let fields = read_fields(line, 2);
        if let Some(want) = host
            && fields[0] != want
        {
            continue;
        }
        let Some(kib) = parse_digits(&fields[1]) else {
            continue;
        };
        if live_pid(&path).is_none_or(|pid| pid == current_pid) {
            continue;
        }
        claims.push(Claim {
            slot: slot.clone(),
            host: fields[0].clone(),
            kib,
        });
    }
    claims
}

/// `busy_on_machine`: the number of live slots whose build runs on `host`, `None` for this
/// machine, as [`slots::live_slots`] reads them; 0 when the slot directory is unreadable.
pub fn builds_on(slot_dir: &Path, host: Option<&str>) -> u32 {
    let held = slots::live_slots(slot_dir, &|pid| slot_alive(&pid.to_string()))
        .unwrap_or_default()
        .iter()
        .filter(|used| used.host.as_deref() == host)
        .count();
    u32::try_from(held).unwrap_or(u32::MAX)
}

/// The entries of `slot_dir` whose name starts with a digit (bash `$dir/[0-9]*`), unsorted.
fn numbered_slots(slot_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(slot_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect()
}

/// The pid in the slot's `pid` file, when that process is alive.
fn live_pid(slot: &Path) -> Option<String> {
    let text = fs::read_to_string(slot.join("pid")).ok()?;
    let pid = text.trim_end_matches('\n');
    slot_alive(pid).then(|| pid.to_owned())
}

/// `remote_admit`: admits the claim against `answer` when `cap_gib` plus `reserve_gb` fits the
/// machine's total memory and `avail` covers the booked need, the live claims' needs still to
/// grow and the reserve (3463-3473); the claim's own `memneed` (own_slot) is not live (3434).
/// With `cpu`, a claim that fits is refused only when the host has no free build slot: its
/// `slots` count is known and the live claims already reach it, and the load per core, plus what
/// the claims made in the last [`LOAD_WINDOW`] are about to add, is above the limit.
#[allow(clippy::too_many_arguments)]
pub fn admit(
    slot_dir: &Path,
    host: &str,
    holder: &str,
    cmd: &str,
    answer: &str,
    from_host: Option<&str>,
    cap_gib: f64,
    reserve_gb: f64,
    policy: &PeakPolicy,
    own_slot: Option<&Path>,
    cpu: Option<CpuLimit>,
) -> Result<Admission, Refusal> {
    let booking = booking(slot_dir, host, cmd, from_host, cap_gib, policy);
    let new_kib = booking.kib;
    let cap_kib = gib_to_kib(cap_gib);
    let reserve_kib = gib_to_kib(reserve_gb);
    let claims = live_claims(slot_dir, Some(host), own_slot);
    let others_kib: u64 = claims.iter().map(|claim| claim.kib).sum();
    let (avail, total, used_kib, load, cores) = match parse_answer(answer) {
        ParsedAnswer::Pause => {
            return Err(refusal(
                "remote-paused",
                format!("build-slot: {holder} runs locally: {host} holds the pause file"),
                None,
            ));
        }
        ParsedAnswer::NoAnswer => {
            return Err(refusal(
                "remote-unreachable",
                format!("build-slot: {holder} runs locally: {host} did not answer"),
                None,
            ));
        }
        ParsedAnswer::NoTotal => {
            return Err(refusal(
                "remote-unreachable",
                format!(
                    "build-slot: {holder} runs locally: {host} did not report its memory total"
                ),
                None,
            ));
        }
        ParsedAnswer::Figures {
            avail,
            total,
            anon,
            load_per_core,
            cores,
        } => (avail, total, anon, load_per_core, cores),
    };
    let live_kib = others_kib.saturating_sub(used_kib);
    let need_kib = new_kib + live_kib + reserve_kib;
    let line = format!(
        "{host} available {} MiB; {cmd} needs {} MiB (booked {} MiB: {}; live claims still to grow {} MiB after {} MiB in use, reserve {} MiB)",
        avail / 1024,
        need_kib / 1024,
        new_kib / 1024,
        booking.basis,
        live_kib / 1024,
        used_kib / 1024,
        reserve_kib / 1024,
    );
    let admission = Admission {
        avail_kib: avail,
        need_kib,
        peak_kib: new_kib,
        live_kib,
        others_kib,
        used_kib,
        reserve_kib,
        total_kib: total,
        line,
        basis: booking.basis,
    };
    let config_kib = cap_kib + reserve_kib;
    if config_kib > total {
        return Err(refusal(
            "remote-over-total",
            format!(
                "build-slot: {holder} runs locally: {host} has {} GiB in total, a {cmd} claim there caps at {} GiB (its memory cap + memoryReserveGb)",
                total / 1_048_576,
                config_kib / 1_048_576,
            ),
            Some(admission),
        ));
    }
    if avail < need_kib {
        return Err(refusal(
            "remote-low-memory",
            format!(
                "build-slot: {holder} runs locally: {host} has {} GiB available, a {cmd} claim there needs {} GiB (booked, the live claims' needs and memoryReserveGb)",
                avail / 1_048_576,
                need_kib / 1_048_576,
            ),
            Some(admission),
        ));
    }
    if let (Some(cpu), Some(load)) = (cpu, load) {
        // A claim is refused for CPU only while the host has no free build slot: the one-minute
        // load average includes the builds this host already holds and its own background work,
        // and with a slot free the machine's slot count is its limit on concurrent builds. A
        // host whose slot count is unknown keeps the refusal at every load above the limit.
        let free_slot = cpu.slots.is_some_and(|slots| claims.len() < slots as usize);
        if !free_slot {
            let recent = claims
                .iter()
                .filter(|claim| claimed_recently(&slot_dir.join(&claim.slot)))
                .count();
            let per_claim = match (cpu.claim_jobs, cores) {
                (Some(0), _) => 1.0,
                (Some(jobs), Some(cores)) => f64::from(jobs) / f64::from(cores),
                _ => 0.0,
            };
            let expected = load + recent as f64 * per_claim;
            if expected > cpu.load_per_core {
                return Err(refusal(
                    "remote-cpu-busy",
                    format!(
                        "build-slot: {holder} runs locally: {host} has a load of {expected:.2} per core ({load:.2} measured, {recent} claims made in the last {} s), over the limit of {} ({})",
                        LOAD_WINDOW.as_secs(),
                        cpu.load_per_core,
                        cpu.key,
                    ),
                    Some(admission),
                ));
            }
        }
    }
    Ok(admission)
}

/// A refusal that clears as the machine's live claims finish, so a waiting claim waits it out.
pub fn waitable(why: &str) -> bool {
    matches!(why, "remote-low-memory" | "remote-cpu-busy")
}

/// A refusal of [`admit`] over memory.
pub fn memory_refusal(why: &str) -> bool {
    matches!(why, "remote-low-memory" | "remote-over-total")
}

/// The slot's `memneed` was written inside [`LOAD_WINDOW`]. It is written when the claim is
/// booked for a run, removed while the claim waits and written again when it is admitted, so its
/// mtime marks the start of the build; `started` marks the slot, which may long precede it.
fn claimed_recently(slot: &Path) -> bool {
    fs::metadata(slot.join("memneed"))
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| at.elapsed().ok().is_none_or(|age| age < LOAD_WINDOW))
}

/// `claim_prio`: 0 for update holders, 1 for an elevated `BUILD_PRIORITY`, 2 for gate and
/// master-tests holders, 3 otherwise. `priority` is `BUILD_PRIORITY` (empty when unset).
pub fn prio(holder: &str, priority: &str) -> u8 {
    let mut prio = 3;
    if holder.starts_with("gate-") || holder == "master-tests" {
        prio = 2;
    }
    if matches!(priority, "urgent" | "high" | "top" | "skip") {
        prio = 1;
    }
    if holder == "update" || holder.starts_with("update-") {
        prio = 0;
    }
    prio
}

/// `memwait_record`: writes the waiting claim's five-field record into
/// `<slot_dir>/memwait/<pid>`. The caller creates the `memwait` directory as `admit_or_wait`
/// does.
pub fn write_waiter(
    slot_dir: &Path,
    host: &str,
    holder: &str,
    priority: &str,
    since_ns: u64,
    peak_kib: u64,
) -> io::Result<()> {
    let path = slot_dir
        .join("memwait")
        .join(std::process::id().to_string());
    let prio = prio(holder, priority);
    fs::write(path, format!("{host} {prio} {since_ns} {holder} {peak_kib}\n"))
}

/// `mem_ahead`: the holder and record path of the first live waiter for `host` that sorts ahead
/// of this claim by queue priority, earlier start (`since_ns`, None starts now and loses ties),
/// then lower pid, considering only waiters whose booked need fits this claim's headroom. Dead
/// waiter records are removed.
#[allow(clippy::too_many_arguments)]
pub fn ahead(
    slot_dir: &Path,
    host: &str,
    holder: &str,
    priority: &str,
    since_ns: Option<u64>,
    own_slot: Option<&Path>,
    admission: &Admission,
) -> Option<(String, PathBuf)> {
    let mine_p = prio(holder, priority);
    let (mine_st, fresh) = match since_ns {
        Some(since) => (since, false),
        None => (now_ns(), true),
    };
    let current_pid = std::process::id();
    let current_pid_text = current_pid.to_string();
    let mut own_kib = 0;
    if let Some(slot) = own_slot {
        let memneed = slot.join("memneed");
        if memneed.is_file()
            && let Ok(content) = fs::read_to_string(&memneed)
        {
            let line = content
                .split_once('\n')
                .map_or(content.as_str(), |(line, _)| line);
            let fields = read_fields(line, 2);
            own_kib = parse_digits(&fields[1]).unwrap_or(0);
        }
    }
    let live = (admission.others_kib + own_kib).saturating_sub(admission.used_kib);
    let headroom =
        admission.avail_kib as i128 - live as i128 - admission.reserve_kib as i128;
    let Ok(entries) = fs::read_dir(slot_dir.join("memwait")) else {
        return None;
    };
    let mut waiters: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            Some((name, path))
        })
        .collect();
    waiters.sort_by(|a, b| a.0.cmp(&b.0));
    for (wpid, path) in waiters {
        if !slot_alive(&wpid) {
            let _ = fs::remove_file(&path);
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(line) = terminated_first_line(&content) else {
            continue;
        };
        let fields = read_fields(line, 5);
        let (waiter_host, wp_text, wst_text, waiter_holder, wk_text) =
            (&fields[0], &fields[1], &fields[2], &fields[3], &fields[4]);
        if waiter_host != host {
            continue;
        }
        let (Some(wp), Some(wst), Some(wk)) = (
            parse_digits(wp_text),
            parse_digits(wst_text),
            parse_digits(wk_text),
        ) else {
            continue;
        };
        if wpid == current_pid_text {
            continue;
        }
        if wk as i128 > headroom {
            continue;
        }
        let earlier = wp < u64::from(mine_p)
            || (wp == u64::from(mine_p)
                && (wst < mine_st
                    || (wst == mine_st
                        && (fresh
                            || parse_digits(&wpid)
                                .is_some_and(|pid| pid < u64::from(current_pid))))));
        if earlier {
            return Some((waiter_holder.clone(), path));
        }
    }
    None
}

enum ParsedAnswer {
    Pause,
    NoAnswer,
    NoTotal,
    Figures {
        avail: u64,
        total: u64,
        anon: u64,
        load_per_core: Option<f64>,
        cores: Option<u32>,
    },
}

fn parse_answer(answer: &str) -> ParsedAnswer {
    let fields: Vec<&str> = answer.split_whitespace().collect();
    let first = fields.first().copied().unwrap_or("");
    if first == "pause" {
        return ParsedAnswer::Pause;
    }
    let Some(avail) = parse_digits(first) else {
        return ParsedAnswer::NoAnswer;
    };
    let Some(total) = fields.get(1).and_then(|field| parse_digits(field)) else {
        return ParsedAnswer::NoTotal;
    };
    let anon = fields.get(2).and_then(|field| parse_digits(field)).unwrap_or(0);
    let load_per_core = fields
        .get(3)
        .and_then(|field| field.parse::<f64>().ok())
        .filter(|load| load.is_finite() && *load >= 0.0);
    let cores = fields
        .get(6)
        .and_then(|field| field.parse().ok())
        .filter(|cores| *cores > 0);
    ParsedAnswer::Figures {
        avail,
        total,
        anon,
        load_per_core,
        cores,
    }
}

fn refusal(why: &'static str, message: String, admission: Option<Admission>) -> Refusal {
    Refusal {
        why,
        message,
        admission,
    }
}

/// GiB to KiB as bash's `$((x * 1048576))`.
fn gib_to_kib(gib: f64) -> u64 {
    (gib * 1_048_576.0) as u64
}

fn readable(path: &Path) -> bool {
    fs::File::open(path).is_ok()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// `grep -E '^[0-9]+$' | tail -n <window>`: the numeric lines of a `.peaks` file's window.
fn peaks_from_file(path: &Path, window: usize) -> Vec<u64> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let mut recs = Vec::new();
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.is_empty() || !line.iter().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(line)
            && let Ok(value) = text.parse::<u64>()
        {
            recs.push(value);
        }
    }
    let start = recs.len().saturating_sub(window);
    recs.split_off(start)
}

/// The max file as one record: `read -r line <"$rec" || line=""`, numeric else none.
fn max_file_peak(path: &Path) -> Option<u64> {
    let content = fs::read_to_string(path).ok()?;
    let line = terminated_first_line(&content)?;
    parse_digits(line.trim_matches(is_ifs_space))
}

/// A `read -r` that succeeds only when a newline terminated the first line.
fn terminated_first_line(content: &str) -> Option<&str> {
    content.find('\n').map(|newline| &content[..newline])
}

fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn is_ifs_space(character: char) -> bool {
    matches!(character, ' ' | '\t')
}

/// Bash's `read -r` into `count` variables over an already-extracted line: the last variable
/// takes the rest of the line, trimmed of IFS whitespace.
fn read_fields(line: &str, count: usize) -> Vec<String> {
    let mut fields = Vec::with_capacity(count);
    let mut rest = line.trim_start_matches(is_ifs_space);
    for index in 0..count {
        if index + 1 == count {
            fields.push(rest.trim_end_matches(is_ifs_space).to_owned());
        } else {
            let end = rest.find(is_ifs_space).unwrap_or(rest.len());
            fields.push(rest[..end].to_owned());
            rest = rest[end..].trim_start_matches(is_ifs_space);
        }
    }
    fields
}

/// `slot_alive`: frank-proc's `process_alive` (the process exists and is not a zombie; EPERM
/// counts as alive).
#[cfg(unix)]
fn slot_alive(pid_text: &str) -> bool {
    pid_text
        .parse::<i32>()
        .is_ok_and(frank_proc::process_groups::process_alive)
}

#[cfg(not(unix))]
fn slot_alive(_pid_text: &str) -> bool {
    false
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
