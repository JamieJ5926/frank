use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, SystemTime};

/// Same cap as the daemon's MAX_LINE in crates/frank_daemon/src/transport.rs:23.
const MAX_LINE: u64 = 1 << 20;
use super::run_record::socket_path;
use super::session_bridge::{RowSource, SessionActivity, SessionRow};
use anyhow::{Context, bail};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
enum DaemonReply {
    Sessions(DaemonReport),
    Error { message: String },
}

#[derive(Deserialize)]
struct DaemonReport {
    sessions: Vec<DaemonRow>,
}

#[derive(Deserialize)]
struct DaemonRow {
    session: String,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    turns: u64,
    #[serde(default)]
    tool_calls: u64,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    advance_age_s: Option<u64>,
    #[serde(default)]
    live: bool,
}

pub fn poll_sessions() -> anyhow::Result<Vec<SessionRow>> {
    let mut stream =
        UnixStream::connect(socket_path()?).context("connect to daemon sessions socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(b"{\"op\":\"sessions\"}\n")?;
    stream.flush()?;

    let mut line = String::new();
    BufReader::new(stream.take(MAX_LINE)).read_line(&mut line)?;
    if !line.is_empty() && !line.ends_with('\n') {
        bail!("daemon sessions reply exceeds {MAX_LINE} bytes");
    }
    if line.is_empty() {
        bail!("daemon closed sessions response");
    }
    let report = match serde_json::from_str::<DaemonReply>(line.trim())? {
        DaemonReply::Sessions(report) => report,
        DaemonReply::Error { message } => bail!("daemon sessions: {message}"),
    };
    let now = SystemTime::now();
    Ok(report
        .sessions
        .into_iter()
        .map(|row| SessionRow {
            id: row.session.clone(),
            path: None,
            project_dir: "daemon".to_owned(),
            repo_dir: String::new(),
            title: row.session,
            model: row.model.unwrap_or_default(),
            started: String::new(),
            mtime: row
                .advance_age_s
                .map(|age| now.checked_sub(Duration::from_secs(age)).unwrap_or(now)),
            msg_count: (row.turns + row.tool_calls) as usize,
            turn_count: row.turns as usize,
            first_preview: String::new(),
            cost: row.cost_usd,
            tokens: None,
            outcome: row.outcome,
            duration: None,
            activity: if row.running || row.live { SessionActivity::Working } else { SessionActivity::Quiet },
            source: RowSource::Daemon,
        })
        .collect())
}
