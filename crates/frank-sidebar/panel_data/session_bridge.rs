use std::path::PathBuf;
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowSource { #[default] Disk, Daemon }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DaemonAvailability { #[default] Unavailable, Available }

/// What a session's turn is doing, as far as the row's source can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionActivity {
    /// No turn runs, or the source does not say.
    #[default]
    Quiet,
    /// A turn runs.
    Working,
    /// A turn is held on an approval or on an answer to a question.
    Waiting,
    /// No turn runs and the last one failed.
    Failed,
}
impl SessionActivity {
    /// Whether a turn is open, held or not.
    pub fn mid_turn(self) -> bool { matches!(self, Self::Working | Self::Waiting) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub path: Option<PathBuf>,
    pub project_dir: String,
    /// The repository folder the row groups, names and colours by; empty when the row names none, and then
    /// `project_dir` is used. `project_dir` stays the folder the session started in.
    pub repo_dir: String,
    pub title: String,
    pub model: String,
    pub started: String,
    pub mtime: Option<SystemTime>,
    pub msg_count: usize,
    pub turn_count: usize,
    pub first_preview: String,
    pub cost: Option<f64>,
    /// The session's total tokens as the daemon counts them, `SessionRowView.tokens`: the provider
    /// total of each assistant reply on the current branch summed, input+output+cache read+cache
    /// write; `None` when not known.
    pub tokens: Option<u64>,
    pub outcome: Option<String>,
    pub duration: Option<Duration>,
    pub activity: SessionActivity,
    pub source: RowSource,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SessionSnapshot {
    pub rows: Vec<SessionRow>,
    pub daemon: DaemonAvailability,
    pub loaded: bool,
    /// The host's last read of its session folder failed, so `rows` is empty or from an earlier read.
    pub read_failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    OpenSession { id: String, path: PathBuf },
    Notice { message: String },
}
