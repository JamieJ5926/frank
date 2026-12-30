//! The one JSON line a lane's settle appends to its `--report-to` file. [`Orch::settle`] writes it,
//! so every way a lane ends writes one line, and a settle of an ended lane writes none.
//!
//! Source: crates/frank-daemon/src/lanes/runtime/events.rs (`append_report`)

use std::io::Write;
use std::time::SystemTime;

use frank_rpc::commands::spawn_lane::is_report_file;

use super::Orch;
use super::registry::LaneState;

/// What the settle that ends a lane writes in place of its state and reason.
pub enum ReportLine {
    /// The report the settle posts, and who it goes from and to on the hub.
    Post {
        from: String,
        to: String,
        text: String,
    },
    /// No line: a wake run that only kept the report an earlier settle already wrote.
    Silent,
}

impl Orch {
    /// Sets the line the next settle of `lane` writes. A lane that already ended keeps none, so
    /// call this with no await before the settle.
    pub fn set_report_line(&mut self, lane: &str, line: ReportLine) {
        if self
            .lanes
            .get(lane)
            .is_some_and(|row| row.state == LaneState::Running)
        {
            self.report_lines.insert(lane.to_owned(), line);
        }
    }

    /// Appends the settled row's line to its `--report-to` file, creating the file when it is
    /// missing. A target that is a session is mailed by the runtime instead. A write error is noted,
    /// not returned, so the settle goes on.
    pub(super) fn write_report_line(
        &self,
        lane: &str,
        set: Option<ReportLine>,
        report: Option<&str>,
    ) {
        let Some(row) = self.lanes.get(lane) else {
            return;
        };
        let Some(path) = row
            .report_to
            .as_deref()
            .filter(|target| is_report_file(target))
        else {
            return;
        };
        let (from, to, text) = match set {
            Some(ReportLine::Silent) => return,
            Some(ReportLine::Post { from, to, text }) => (from, to, text),
            None => {
                let error = row.error.as_deref().unwrap_or_default();
                let text = match row.state {
                    LaneState::Running | LaneState::Unknown => return,
                    LaneState::Completed => report.unwrap_or("completed").to_owned(),
                    LaneState::Failed => format!("failed: {error}"),
                    LaneState::Cancelled => format!("cancelled: {error}"),
                    LaneState::Budget => format!("budget: {error}"),
                };
                (lane.to_owned(), String::new(), text)
            }
        };
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let line =
            serde_json::json!({"lane": lane, "from": from, "to": to, "text": text, "at": at});
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{line}"));
        if let Err(error) = written {
            eprintln!("frank-daemon: lane {lane} report not written to {path}: {error}");
        }
    }
}
