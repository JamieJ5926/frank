//! Pure disk decision for `tools/build-slot.sh`: the floor plus live reserves, the reclaim
//! hysteresis, and the seconds until free space reaches the floor.

use std::fmt;
use std::path::{Path, PathBuf};

/// One GiB in bytes.
pub const GIB: u64 = 1024 * 1024 * 1024;

/// The free space a claim must keep: the floor, every live held reserve, and this claim's reserve.
pub fn reserve_sum_kb(floor_kb: u64, held_kb: &[u64], my_reserve_kb: u64) -> u64 {
    let held = held_kb.iter().copied().fold(0, u64::saturating_add);
    floor_kb.saturating_add(held).saturating_add(my_reserve_kb)
}

/// Whether the reclaim runs at `free_kb`: it starts below `reclaim_at_kb` and, once running,
/// keeps going until free rises above `reclaim_at_kb`.
pub fn reclaim_step(free_kb: u64, reclaim_at_kb: u64, reclaiming: bool) -> bool {
    if reclaiming {
        free_kb <= reclaim_at_kb
    } else {
        free_kb < reclaim_at_kb
    }
}

/// Free bytes an unprivileged writer can use. None when the probe fails.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    let c = std::ffi::CString::new(bytes).ok()?;
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Free space on the volume `dir` sits on, against `gate.diskFloorGb`. The probe reads the
/// nearest existing ancestor of `dir`, so a dir that is not made yet is measured on its volume.
pub struct DiskFloor {
    pub dir: PathBuf,
    pub free_bytes: Option<u64>,
    pub floor_gb: u64,
}

pub fn disk_floor(path: &Path, floor_gb: u64) -> DiskFloor {
    let dir = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(path)
        .to_path_buf();
    let free_bytes = free_disk_bytes(&dir);
    DiskFloor {
        dir,
        free_bytes,
        floor_gb,
    }
}

impl DiskFloor {
    /// False when the probe failed: an unknown volume is not short.
    pub fn is_short(&self) -> bool {
        self.free_bytes
            .is_some_and(|free| free < self.floor_gb.saturating_mul(GIB))
    }
}

impl fmt::Display for DiskFloor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.free_bytes {
            Some(free) => write!(
                f,
                "{:.1} GiB free, floor {} GiB",
                free as f64 / GIB as f64,
                self.floor_gb
            ),
            None => f.write_str("free disk unknown"),
        }
    }
}
