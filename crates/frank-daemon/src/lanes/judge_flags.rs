//! The settle judge: scores a completed lane's report against its brief's acceptance bullets and
//! appends the verdicts to `data/judge-flags.tsv`. Flags only: nothing here changes a settle.

use std::cell::RefCell;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use frank_runtime::judge;
use frank_session::session::{SessionEntry, SessionManager};
use frank_settings::judge::JudgeSettings;
use frank_settings::secrets::SecretsSettings;
use frank_types::{JudgeTally, Message, UserContent, UserMessageContent};

use crate::orch::Orch;

/// One settled lane's inputs to the judge. `report` is `None` unless the lane completed with an
/// output; `sha` is the READY sha the report claims, if any.
pub(crate) struct Judging {
    pub(crate) orch: Rc<RefCell<Orch>>,
    pub(crate) agent_dir: PathBuf,
    /// The lane's working directory, whose env files the judge's mask scrubs.
    pub(crate) cwd: PathBuf,
    pub(crate) archive_path: Option<String>,
    /// `[judge]` from the lane's settings: `at_settle`, `threshold` and the model limits.
    pub(crate) judge: JudgeSettings,
    /// `[judge]` from the global layer: the endpoint and key location.
    pub(crate) credentials: JudgeSettings,
    /// `[secrets]` from the lane's settings: the rules the judge's mask scrubs with.
    pub(crate) secrets: SecretsSettings,
    pub(crate) lane: String,
    /// The lane's transcript. Its first user message is the original brief, read only when judging.
    pub(crate) transcript: PathBuf,
    /// The lane's settle counter when this judge was spawned. A tally for an older settle is dropped.
    pub(crate) settle: u32,
    pub(crate) report: Option<String>,
    pub(crate) sha: Option<String>,
}

/// Runs the judge for a settled lane on a detached local task. Returns at once when the judge is
/// off or there is no report; a judge error is one stderr line and changes nothing. The transcript
/// is read on a blocking thread, so the daemon thread never parses it.
pub(crate) fn spawn(judging: Judging) {
    let Judging {
        orch,
        agent_dir,
        cwd,
        archive_path,
        judge,
        credentials,
        secrets,
        lane,
        transcript,
        settle,
        report,
        sha,
    } = judging;
    let Some(report) = report.filter(|_| judge.at_settle) else {
        return;
    };
    crate::slow_step::spawn_named("judge_flags_settle_score", async move {
        let threshold = judge.threshold;
        let blocking_lane = lane.clone();
        let append_agent_dir = agent_dir.clone();
        let scored = tokio::task::spawn_blocking(move || {
            let Some(brief) = brief_of(&transcript) else {
                eprintln!(
                    "frank-daemon: lane {blocking_lane} settle judge skipped: its transcript holds no original brief"
                );
                return Ok(None);
            };
            judge::score_settled(&judge, &credentials, &secrets, &agent_dir, &cwd, archive_path.as_deref(), &brief, &report)
        })
        .await;
        let settled = match scored {
            Ok(Ok(Some(settled))) => settled,
            Ok(Ok(None)) => return,
            Ok(Err(error)) => {
                eprintln!("frank-daemon: lane {lane} settle judge: {error:#}");
                return;
            }
            Err(error) => {
                eprintln!("frank-daemon: lane {lane} settle judge: {error}");
                return;
            }
        };
        let label = orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.label.clone())
            .unwrap_or_default();
        let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let rows = judge::flag_rows(&time, &lane, &label, sha.as_deref(), &settled, threshold);
        if let Err(error) = append_rows(&append_agent_dir, &rows) {
            eprintln!("frank-daemon: lane {lane} judge flags: {error}");
        }
        let pass = judge::passes(&settled.verdicts, threshold);
        let total = settled.verdicts.len();
        orch.borrow_mut()
            .record_judge(&lane, settle, JudgeTally { pass, total });
    });
}

/// The lane's original brief: the first user message in its full transcript. Read from the entries,
/// not the context window, because a compaction leaves the summary first in the window.
fn brief_of(path: &Path) -> Option<String> {
    let manager = SessionManager::open_read_only(path).ok()?;
    manager.entries().ok()?.iter().find_map(|entry| {
        let SessionEntry::Message(message) = &**entry else {
            return None;
        };
        let Message::User(user) = &message.message else {
            return None;
        };
        Some(match &user.content {
            UserMessageContent::Text(text) => text.clone(),
            UserMessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    UserContent::Text(text) => Some(text.text.as_str()),
                    UserContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        })
    })
}

/// Appends one line per row to `<agent_dir>/data/judge-flags.tsv`, creating `data` when missing.
fn append_rows(agent_dir: &Path, rows: &[String]) -> std::io::Result<()> {
    let data = agent_dir.join("data");
    frank_fs::durable_write::create_private_dir(&data)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("judge-flags.tsv"))?;
    for row in rows {
        file.write_all(format!("{row}\n").as_bytes())?;
    }
    Ok(())
}
