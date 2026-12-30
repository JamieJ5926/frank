//! A scratch or lane-scoped process has no owner once its directory is removed, so it watches for that.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The directory a scratch or lane-scoped process started in.
#[cfg(unix)]
pub struct Home {
    path: PathBuf,
    /// Held open so no later directory can take its inode.
    _open: File,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl Home {
    /// `None` for any other agent dir, which is never checked, and for a `dir` that cannot be opened.
    pub fn watch(agent_dir: &Path, dir: &Path) -> Option<Self> {
        if !(is_scratch(agent_dir) || is_lane_scoped(agent_dir)) {
            return None;
        }
        let open = File::open(dir).ok()?;
        let meta = open.metadata().ok()?;
        Some(Self {
            path: dir.to_path_buf(),
            _open: open,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    /// Whether the directory was removed or replaced. A path that cannot be read for another reason is not gone.
    pub fn gone(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(meta) => (meta.dev(), meta.ino()) != (self.dev, self.ino),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    /// The watched directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The agent directory with symlinks resolved. A directory that does not exist yet resolves
/// through its deepest existing ancestor, so a fresh one-shot dir is judged where it will live.
fn resolve(agent_dir: &Path) -> PathBuf {
    let mut existing = agent_dir;
    let mut missing = Vec::new();
    while !existing.exists() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break;
        };
        missing.push(name);
        existing = parent;
    }
    let mut resolved = existing
        .canonicalize()
        .unwrap_or_else(|_| existing.to_path_buf());
    resolved.extend(missing.iter().rev());
    resolved
}

/// Whether the agent directory lives under the OS temp directory or `/tmp`. Both roots are
/// canonical: on macOS `/tmp` is `/private/tmp` and the temp directory sits under `/var/folders`.
/// The scratch idle limit and the machine guard both use this, so a scratch daemon is judged one way.
pub fn is_scratch(agent_dir: &Path) -> bool {
    let dir = resolve(agent_dir);
    [std::env::temp_dir(), PathBuf::from("/tmp")]
        .into_iter()
        .map(|root| root.canonicalize().unwrap_or(root))
        .any(|root| dir.starts_with(root))
}

/// Whether the agent directory belongs to one lane: a `lanes/<lane…>/` directory under an agent dir.
/// A daemon started there exists for that lane's own test and has no owner once the lane settles, so
/// it never forwards to a peer machine and its idle exit is capped the same way a scratch daemon's is
/// (`idle_exit_secs`). The live agent dir's own `daemon/` directory never matches.
pub fn is_lane_scoped(agent_dir: &Path) -> bool {
    resolve(agent_dir).components().zip(resolve(agent_dir).components().skip(1)).any(
        |(parent, child)| {
            parent.as_os_str() == "lanes"
                && child.as_os_str().to_string_lossy().starts_with("lane")
        },
    )
}
