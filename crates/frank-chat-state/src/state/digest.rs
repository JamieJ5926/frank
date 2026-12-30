//! The chat-open digest: the landings and the daemon lanes that settled since the chat last opened,
//! drawn once as one transcript notice, newest first.

use std::cmp::Reverse;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::{Local, NaiveDateTime, TimeZone as _};
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::inbox::InboxSettings;
use frank_rpc::client::UnixClient;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::LaneRow;
use frank_types::LaneState;

use super::ChatState;
use frank_diagnostics::status::resolve;

/// The file under the agent's data dir that holds the Unix seconds the chat last opened.
pub const LAST_OPEN_FILE: &str = "chat-last-open";

/// What the chat-open digest holds until it is drawn: its lines (None when `inbox.digestOnOpen` is
/// off or nothing settled), the Unix seconds the open read the sources, and the stamp file.
#[derive(Debug)]
pub struct Digest {
    pub(crate) lines: Option<String>,
    pub(crate) opened_at: i64,
    pub(crate) path: PathBuf,
}

/// Reads the digest for this open: the landings and the daemon lanes that settled since the chat
/// last opened. A landing record or the daemon that cannot be read is a warning, and the digest has
/// no lines for it. It does not write the stamp: `Digest::show` does, once the notice is drawn.
pub async fn read_on_open(state: &mut ChatState, setup: &Setup, agent_dir: &Path) -> Digest {
    let path = agent_dir.join("data").join(LAST_OPEN_FILE);
    let last_open = match read_last_open(&path) {
        Ok(last_open) => last_open,
        Err(error) => {
            state.push_warning(format!("{}: {error:#}", path.display()));
            0
        }
    };
    // Taken before the reads, so the stamp never runs ahead of what the reads could have seen.
    let opened_at = unix_now();
    let inbox = setup.loaded.settings.get::<InboxSettings>();
    let lines = if inbox.digest_on_open {
        let mut entries = landing_entries(setup, agent_dir, last_open, state);
        entries.extend(lane_entries(setup, agent_dir, last_open, state).await);
        let max = usize::try_from(inbox.digest_max_lines.max(1)).unwrap_or(usize::MAX);
        let lines = newest_lines(entries, max);
        (!lines.is_empty()).then(|| lines.join("\n"))
    } else {
        None
    };
    Digest {
        lines,
        opened_at,
        path,
    }
}

impl Digest {
    /// Draws the notice when there are lines, then writes the stamp. A stamp write error is a
    /// warning, as on every open.
    pub fn show(self, state: &mut ChatState) {
        if let Some(lines) = self.lines {
            state.push_notice(lines);
        }
        if let Err(error) = write_last_open(&self.path, self.opened_at) {
            state.push_warning(format!("{}: {error:#}", self.path.display()));
        }
    }
}

/// Draws the digest that waits for the session it belongs to (`frank -r`), when one waits.
pub fn draw_pending(state: &mut ChatState) {
    if let Some(digest) = state.pending_digest.take() {
        digest.show(state);
    }
}

/// The digest's lines from `(time, line)` entries: the newest `max` of them, newest first.
fn newest_lines(mut entries: Vec<(i64, String)>, max: usize) -> Vec<String> {
    entries.sort_by_key(|(at, _)| Reverse(*at));
    entries
        .into_iter()
        .take(max)
        .map(|(_, line)| line)
        .collect()
}

/// `landed <unit> <sha8>` for each landing record row after `last_open`. A row that does not parse
/// as `time unit sha ...` with a `time` in the lander's format is not a landing.
fn landing_entries(
    setup: &Setup,
    agent_dir: &Path,
    last_open: i64,
    state: &mut ChatState,
) -> Vec<(i64, String)> {
    let gate = setup.loaded.settings.get::<GateSettings>();
    let read = resolve(&gate.landings_file, Some(agent_dir)).and_then(|path| {
        match fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(anyhow::Error::from(error).context(path.display().to_string())),
        }
    });
    let text = match read {
        Ok(text) => text,
        Err(error) => {
            state.push_warning(format!("digest landings: {error:#}"));
            return Vec::new();
        }
    };
    text.lines()
        .filter_map(|row| {
            let columns: Vec<&str> = row.split('\t').collect();
            let [time, unit, sha, ..] = columns[..] else {
                return None;
            };
            let at = landed_at(time)?;
            // Landing and settled times are whole seconds, so an event in the stamp's second may have
            // come after the open; it is kept, which can show it twice in that second rather than drop it.
            (at >= last_open).then(|| {
                let sha8: String = sha.chars().take(8).collect();
                (at, format!("landed {unit} {sha8}"))
            })
        })
        .collect()
}

/// `failed` and `READY` lines for each daemon lane that settled after `last_open`. A lane the
/// daemon cannot list is a warning, and the digest has no lane lines.
async fn lane_entries(
    setup: &Setup,
    agent_dir: &Path,
    last_open: i64,
    state: &mut ChatState,
) -> Vec<(i64, String)> {
    let rows = match daemon_lanes(setup, agent_dir).await {
        Ok(rows) => rows,
        Err(error) => {
            state.push_warning(format!("digest lanes: {error:#}"));
            return Vec::new();
        }
    };
    rows.iter()
        .filter_map(|row| {
            let at = i64::try_from(row.settled_at?).ok()?;
            // Whole seconds, as above: an event in the stamp's second is kept, not dropped.
            if at < last_open {
                return None;
            }
            let label = row.label.as_deref().unwrap_or("-");
            let word = match row.state {
                LaneState::Failed => "failed",
                LaneState::Completed => "READY",
                _ => return None,
            };
            Some((at, format!("{word} {} {} {label}", row.lane, row.seat)))
        })
        .collect()
}

async fn daemon_lanes(setup: &Setup, agent_dir: &Path) -> Result<Vec<LaneRow>> {
    let dir = &setup.global_only.settings.get::<DaemonSettings>().dir;
    let paths = DaemonPaths::resolve(dir, agent_dir)?;
    let fetch = async {
        let mut client = UnixClient::connect(&paths.socket()).await?;
        Ok::<_, anyhow::Error>(client.lanes().await?)
    };
    match tokio::time::timeout(frank_daemon_control::daemon_spawn::PROBE_TIMEOUT, fetch).await {
        Ok(rows) => rows,
        Err(_) => Err(anyhow::anyhow!(
            "the daemon did not answer within {:?}",
            frank_daemon_control::daemon_spawn::PROBE_TIMEOUT
        )),
    }
}

/// The Unix seconds the chat last opened. A missing file is a first open, which reads as 0.
pub fn read_last_open(path: &Path) -> Result<i64> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().parse()?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

fn write_last_open(path: &Path, now: i64) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    frank_fs::durable_write::durable_write(path, now.to_string().as_bytes())?;
    Ok(())
}

/// The lander's `time` column, `date +%FT%T` in local time, as Unix seconds.
fn landed_at(time: &str) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S").ok()?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|at| at.timestamp())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}
