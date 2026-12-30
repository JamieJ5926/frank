//! Filesystem copy-on-write views for agent worktrees.
//!
//! A backend gives the caller a writable `merged` view of a read-only `lower` tree: APFS
//! `clonefile(2)` reflinks on macOS, ZFS snapshot+clone on unix hosts with a ZFS pool, or a plain
//! recursive copy in [`BackendKind::Rcopy`] everywhere else.
//!
//! Callers program to the [`IsolationBackend`] trait and resolve implementations through
//! [`backend`] and [`resolve`], so a backend swaps without touching callers. [`Diff`] is the shared
//! change-capture shape every backend returns.
//!
//! Boundary: backends create ordinary filesystem copies only. This module provides no sandboxing,
//! no mount namespaces, and no access control: a merged tree is a plain directory the workload can
//! read and write, and nothing here confines process execution. Backends whose platform
//! prerequisite is missing report [`IsoError::Unavailable`] from [`IsolationBackend::probe`] and
//! [`IsolationBackend::start`] instead of faking isolation; [`resolve`] skips them in favour of the
//! next candidate in [`auto_order`], ending at [`BackendKind::Rcopy`].
//!
//! [`BackendKind::Ssh`] is the one backend whose workload does not run on this host. An unreachable
//! guest is `Unavailable` like any other missing prerequisite, and it never falls back to a local
//! run.

use std::{fmt, path::Path, pin::Pin, str::FromStr};

use frank_config::isolation::IsolationSettings;

pub mod apfs;
pub mod bounded;
pub mod diff;
mod guest_markers;
pub mod lane;
pub mod lane_workspace;
pub mod ownership;
pub mod rcopy;
pub mod remote_path;
pub mod ssh;
pub mod ssh_sync;
pub mod zfs;

pub use bounded::{BoundedWorkspace, diff_bounded_workspace, start_bounded_workspace};
pub use diff::{Baseline, ChangeKind, Diff, FileChange, baseline, default_diff, diff_since};

/// Stable identifier for which isolation backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    /// APFS `clonefile(2)` reflink clone (macOS).
    Apfs,
    /// btrfs `subvolume snapshot` clone (Linux + btrfs).
    Btrfs,
    /// ZFS dataset snapshot+clone (Linux/FreeBSD/macOS + a ZFS pool).
    Zfs,
    /// Linux `FICLONE` per-file reflink tree (btrfs, XFS+reflink, bcachefs, ...).
    LinuxReflink,
    /// Kernel `overlay` filesystem (Linux), with optional `fuse-overlayfs` fallback.
    Overlayfs,
    /// Windows `FSCTL_DUPLICATE_EXTENTS_TO_FILE` block clone tree (NTFS/ReFS).
    WindowsBlockClone,
    /// Windows Projected File System.
    Projfs,
    /// Remote lane directory on an SSH guest host, with the local `merged` directory holding the
    /// fetched result.
    Ssh,
    /// `git worktree` when `lower` is a git repo, otherwise plain recursive copy. Always available;
    /// the universal fallback.
    Rcopy,
}

impl BackendKind {
    /// Short, stable string identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apfs => "apfs",
            Self::Btrfs => "btrfs",
            Self::Zfs => "zfs",
            Self::LinuxReflink => "linux-reflink",
            Self::Overlayfs => "overlayfs",
            Self::WindowsBlockClone => "windows-block-clone",
            Self::Projfs => "projfs",
            Self::Ssh => "ssh",
            Self::Rcopy => "rcopy",
        }
    }
}

impl FromStr for BackendKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "apfs" => Self::Apfs,
            "btrfs" => Self::Btrfs,
            "zfs" => Self::Zfs,
            "linux-reflink" | "reflink" => Self::LinuxReflink,
            "overlayfs" => Self::Overlayfs,
            "windows-block-clone" | "block-clone" => Self::WindowsBlockClone,
            "projfs" => Self::Projfs,
            "ssh" => Self::Ssh,
            "rcopy" => Self::Rcopy,
            _ => return Err(format!("unknown isolation backend `{s}`")),
        })
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// `Ssh` sits immediately before `Rcopy` in every host order: where it is elected it must win over
// the local copy fallback, because the point of the backend is that the local copy never runs the
// workload. `Rcopy` stays last and is the enforced final fallback.
#[cfg(target_os = "macos")]
const MACOS_AUTO_ORDER: &[BackendKind] = &[
    BackendKind::Apfs,
    BackendKind::Zfs,
    BackendKind::Ssh,
    BackendKind::Rcopy,
];
#[cfg(target_os = "linux")]
const LINUX_AUTO_ORDER: &[BackendKind] = &[
    BackendKind::Btrfs,
    BackendKind::Zfs,
    BackendKind::LinuxReflink,
    BackendKind::Overlayfs,
    BackendKind::Ssh,
    BackendKind::Rcopy,
];
#[cfg(windows)]
const WINDOWS_AUTO_ORDER: &[BackendKind] = &[
    BackendKind::WindowsBlockClone,
    BackendKind::Projfs,
    BackendKind::Ssh,
    BackendKind::Rcopy,
];
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const FALLBACK_AUTO_ORDER: &[BackendKind] = &[BackendKind::Rcopy];

/// Result of a backend probe.
///
/// `available == false` means [`IsolationBackend::start`] will fail with [`IsoError::Unavailable`];
/// `reason` is a human-readable explanation suitable for surfacing in a UI.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub available: bool,
    pub reason: Option<String>,
}

impl ProbeResult {
    pub const fn available() -> Self {
        Self {
            available: true,
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
        }
    }
}

/// Error returned by every backend operation.
///
/// `Unavailable` is the only variant callers treat specially: it means the platform prerequisite is
/// missing, so the workload falls back rather than surfacing a hard failure.
#[derive(Debug, Clone)]
pub enum IsoError {
    Unavailable(String),
    Other(String),
}

impl IsoError {
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::Unavailable(msg.into())
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    pub const fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(m) | Self::Other(m) => m,
        }
    }
}

impl fmt::Display for IsoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for IsoError {}

pub type IsoResult<T> = Result<T, IsoError>;

pub type IsoFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Backend contract.
///
/// `lower` is the read-only source tree; `merged` is the destination where the writable view is
/// materialised. Implementations tear `merged` down in [`stop`](Self::stop).
///
/// `merged` is always a path on this host. A backend that runs the workload elsewhere materialises
/// the result into `merged` (see [`ssh::SshBackend`]) rather than handing back a path only the
/// remote side can resolve.
///
/// `start` and `stop` are synchronous because the platform primitives they wrap are blocking calls.
/// [`diff`](Self::diff) is async because it walks trees and reads files.
pub trait IsolationBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    fn probe(&self) -> ProbeResult;

    fn start(&self, lower: &Path, merged: &Path) -> IsoResult<()>;

    fn stop(&self, merged: &Path) -> IsoResult<()>;

    /// Capture the changes between `lower` and the current state of `merged`.
    fn diff<'a>(&'a self, lower: &'a Path, merged: &'a Path) -> IsoFuture<'a, IsoResult<Diff>> {
        Box::pin(diff::default_diff(lower, merged))
    }
}

/// A backend this build does not implement on any host. It reports `Unavailable` and never
/// creates `merged`, so there is nothing for [`stop`](IsolationBackend::stop) to remove.
struct Unbuilt {
    kind: BackendKind,
    reason: &'static str,
}

impl IsolationBackend for Unbuilt {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn probe(&self) -> ProbeResult {
        ProbeResult::unavailable(self.reason)
    }

    fn start(&self, _lower: &Path, _merged: &Path) -> IsoResult<()> {
        Err(IsoError::unavailable(format!(
            "{} isolation unavailable on this host: {}",
            self.kind.as_str(),
            self.reason
        )))
    }

    fn stop(&self, _merged: &Path) -> IsoResult<()> {
        Ok(())
    }
}

/// Look up a backend by [`BackendKind`].
///
/// Every kind is dispatchable in every build. A backend unavailable on the current host fails
/// [`probe`](IsolationBackend::probe) with `available = false` and rejects
/// [`start`](IsolationBackend::start) with [`IsoError::Unavailable`], so callers can mirror a mode
/// setting without an extra platform check.
pub fn backend(kind: BackendKind, settings: &IsolationSettings) -> Box<dyn IsolationBackend> {
    match kind {
        BackendKind::Apfs => Box::new(apfs::ApfsBackend),
        BackendKind::Btrfs => Box::new(Unbuilt {
            kind,
            reason: "btrfs snapshot isolation is Linux-only and not built in this crate",
        }),
        BackendKind::Zfs => Box::new(zfs::ZfsBackend),
        BackendKind::LinuxReflink => Box::new(Unbuilt {
            kind,
            reason: "Linux FICLONE reflink isolation is Linux-only and not built in this crate",
        }),
        BackendKind::Overlayfs => Box::new(Unbuilt {
            kind,
            reason: "overlayfs isolation is Linux-only and not built in this crate",
        }),
        BackendKind::WindowsBlockClone => Box::new(Unbuilt {
            kind,
            reason: "Windows block-clone isolation is Windows-only and not built in this crate",
        }),
        BackendKind::Projfs => Box::new(Unbuilt {
            kind,
            reason: "ProjFS isolation is Windows-only and not built in this crate",
        }),
        BackendKind::Ssh => Box::new(ssh::SshBackend::new(settings)),
        BackendKind::Rcopy => Box::new(rcopy::RcopyBackend),
    }
}

/// Backend preference order for automatic isolation on this build target.
///
/// Tries filesystem-native snapshot and reflink mechanisms first, then mount and projection
/// overlays, and keeps [`BackendKind::Rcopy`] as the universal final fallback.
pub const fn auto_order() -> &'static [BackendKind] {
    #[cfg(target_os = "macos")]
    {
        MACOS_AUTO_ORDER
    }
    #[cfg(target_os = "linux")]
    {
        LINUX_AUTO_ORDER
    }
    #[cfg(windows)]
    {
        WINDOWS_AUTO_ORDER
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        FALLBACK_AUTO_ORDER
    }
}

/// Outcome of [`resolve`].
///
/// `kind` is the first host-available backend to try. `candidates` lists every host-available
/// backend in fallback order, starting with `kind`, so callers can retry when a backend rejects a
/// specific path at [`IsolationBackend::start`]. `fell_back` is `true` when a preferred choice was
/// unusable. `reason` carries the first unavailable probe's explanation.
#[derive(Debug, Clone)]
pub struct Resolution {
    pub kind: BackendKind,
    pub candidates: Vec<BackendKind>,
    pub fell_back: bool,
    pub reason: Option<String>,
}

/// Pick the best backend whose host-level prerequisites are available.
///
/// `preferred` wins when given. Otherwise the `backend` setting names it, and `auto` names none.
/// A preferred backend that probes available is tried first; the rest of [`auto_order`] follows,
/// skipping it. The probe is host-level only: some backends still reject a specific `lower` and
/// `merged` pair at [`IsolationBackend::start`].
pub fn resolve(settings: &IsolationSettings, preferred: Option<BackendKind>) -> Resolution {
    let preferred = preferred.or_else(|| settings.backend.parse().ok());
    let mut reason = None;
    let mut candidates = Vec::with_capacity(auto_order().len() + usize::from(preferred.is_some()));

    if let Some(p) = preferred {
        let probe = backend(p, settings).probe();
        if probe.available {
            candidates.push(p);
        } else {
            reason = probe.reason;
        }
    }

    for candidate in auto_order() {
        if Some(*candidate) == preferred {
            continue;
        }
        let probe = backend(*candidate, settings).probe();
        if probe.available {
            candidates.push(*candidate);
        } else if reason.is_none() {
            reason = probe.reason;
        }
    }

    if candidates.is_empty() {
        candidates.push(BackendKind::Rcopy);
    }
    let kind = candidates[0];
    let fell_back = match preferred {
        Some(p) => kind != p,
        None => kind != auto_order()[0],
    };

    Resolution {
        kind,
        candidates,
        fell_back,
        reason,
    }
}
