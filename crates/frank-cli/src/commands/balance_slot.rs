//! `frank balance` slot helpers: the remote claim's peak policy and release row, the waiter
//! records and the wait.log rows. Moved out of balance.rs to keep that file under its size limit.
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use frank_loadbalance::memory;

use super::balance::{AdmitArgs, ReleaseArgs};

/// `tools/build-slot.sh`'s `BUILD_PEAK_WINDOW` (3358-3360).
const PEAK_WINDOW: usize = 100;
const QUEUE_CHECK_SLICE_MS: u64 = 200;
/// How often a claim held by queue order checks that the waiter ahead of it is still queued.
const QUEUE_CHECK_SLICE: Duration = Duration::from_millis(QUEUE_CHECK_SLICE_MS);

/// Runs the remote-claim form of `frank balance release`: records the finished claim's peak in
/// the slot directory's `memclass` and appends its release row to `wait.log`. Without
/// `--peak-mib` nothing is written (bash 3415).
pub(super) fn release_peak(args: &ReleaseArgs) -> Result<(), String> {
    let Some(peak_mib) = args.peak_mib else {
        return Ok(());
    };
    let Some(exit) = args.exit else {
        return Err("--exit is required with --peak-mib".to_owned());
    };
    let claim = Path::new(&args.claim);
    let slot_dir = claim
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("{}: no parent directory", claim.display()))?;
    let memneed_path = claim.join("memneed");
    let memneed = fs::read_to_string(&memneed_path)
        .map_err(|error| format!("{}: {error}", memneed_path.display()))?;
    let host = memneed
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .ok_or_else(|| format!("{}: no host", memneed_path.display()))?;
    let cmd_path = claim.join("cmd");
    let cmd = fs::read_to_string(&cmd_path)
        .map_err(|error| format!("{}: {error}", cmd_path.display()))?;
    let cmd = cmd.trim_end_matches('\n');
    memory::record_peak(slot_dir, host, cmd, peak_mib, PEAK_WINDOW)
        .map_err(|error| format!("{}: {error}", slot_dir.join("memclass").display()))?;
    append_wait_row(
        slot_dir,
        &format!("released exit={exit} peak_mib={peak_mib}"),
    );
    Ok(())
}

/// The `--slot` directory when it is non-empty (bash `${s:-}`).
pub(super) fn own_slot(args: &AdmitArgs) -> Option<&Path> {
    args.slot
        .as_deref()
        .filter(|slot| !slot.as_os_str().is_empty())
}

/// `rm -f "$dir/memwait/$$"`: removes this process's waiter record and the pid the caller
/// named with `--pid`.
pub(super) fn clear_waiters(memwait: &Path, own_record: &Path, pid: Option<i32>) {
    let _ = fs::remove_file(own_record);
    if let Some(pid) = pid {
        let _ = fs::remove_file(memwait.join(pid.to_string()));
    }
}

/// Sleeps for `poll`, ending early once `blocker`, the waiter record a claim is queued behind,
/// is gone. True when the whole interval passed.
pub(super) fn sleep_poll(poll: Duration, blocker: Option<&Path>) -> bool {
    let Some(blocker) = blocker else {
        std::thread::sleep(poll);
        return true;
    };
    let started = Instant::now();
    while let Some(left) = poll
        .checked_sub(started.elapsed())
        .filter(|left| !left.is_zero())
    {
        if !blocker.exists() {
            return false;
        }
        std::thread::sleep(left.min(QUEUE_CHECK_SLICE));
    }
    true
}

/// Appends one row to `<slot_dir>/wait.log`, prefixed with local time as bash's
/// `$(date +%FT%T)`.
pub(super) fn append_wait_row(slot_dir: &Path, row: &str) {
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(slot_dir.join("wait.log"))
    {
        let _ = file.write_all(format!("{} {row}\n", local_timestamp()).as_bytes());
    }
}

/// Local time as bash's `date +%FT%T`: `YYYY-MM-DDTHH:MM:SS`.
fn local_timestamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: localtime_r reads `seconds` and writes the broken-down time into `tm`.
    let tm = unsafe {
        if libc::localtime_r(&seconds, tm.as_mut_ptr()).is_null() {
            return String::new();
        }
        tm.assume_init()
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Nanoseconds since the Unix epoch, as bash's `date +%s%N`.
pub(super) fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
