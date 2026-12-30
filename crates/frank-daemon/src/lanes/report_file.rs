//! A settled lane's report file: the report text saved under `lanes.reportDir` with front matter that
//! names the lane. Settle is its one writer, and a lane whose kind has a template gets it in its brief.

use std::path::{Path, PathBuf};

use frank_archive::session_archive::lane_facts::DeliverableKind;
use frank_loader::brief::{missing_headings, with_report_template};
use frank_settings::Settings;
use frank_settings::lanes::LanesSettings;

use crate::orch::Orch;
use crate::orch::registry::report_kind;

/// The deliverable a lane runs under: its brief's `deliverable:` line, read before the brief is
/// rendered, or a revive's origin's, as it keeps its playbook.
pub fn lane_deliverable(orch: &Orch, revived_from: Option<&str>, task: &str) -> Option<String> {
    match revived_from {
        Some(from) => orch.lane_or_archived(from).and_then(|row| row.deliverable.clone()),
        None => DeliverableKind::from_brief(task).map(|kind| kind.as_str().to_owned()),
    }
}

/// The file a lane's report is saved as, under its folder in `lanes.reportDir`.
const REPORT_FILE: &str = "report.md";

/// A settled lane's report, ready to save: the front matter fields and the report text.
pub struct ReportFile {
    dir: PathBuf,
    lane: String,
    label: Option<String>,
    seat: String,
    model: Option<String>,
    kind: Option<String>,
    /// The lane's head, or its start head as `base`, when the row has one.
    sha: Option<(&'static str, String)>,
    missing: Vec<String>,
    report: String,
}

/// The template `lanes.reportTemplates` names for `kind`, read from its file, or `None` when the kind
/// has no row. An absolute path is read as written, `~` is expanded, and a relative path is read
/// under `agent_dir` when that file exists, else under `seed`.
pub fn report_template(
    lanes: &LanesSettings,
    kind: &str,
    agent_dir: &Path,
    seed: &Path,
) -> Result<Option<String>, String> {
    let Some(value) = lanes.report_templates.get(kind) else {
        return Ok(None);
    };
    let expanded = frank_fs::path_utils::expand_tilde(value)
        .map_err(|error| format!("report template {value}: {error}"))?;
    let path = if expanded.is_absolute() {
        expanded
    } else if agent_dir.join(&expanded).is_file() {
        agent_dir.join(expanded)
    } else {
        seed.join(expanded)
    };
    std::fs::read_to_string(&path)
        .map(Some)
        .map_err(|error| format!("report template {}: {error}", path.display()))
}

/// The brief with its kind's report template under `# Report`. A template that cannot be read, or a
/// `# Report` section that cannot be replaced, is logged and the brief runs without it.
pub fn brief_with_template(settings: &Settings, agent_dir: &Path, kind: &str, task: String) -> String {
    let template = frank_settings::assets::seed_dir(settings)
        .map_err(|error| error.to_string())
        .and_then(|seed| report_template(&settings.get::<LanesSettings>(), kind, agent_dir, &seed));
    match template {
        Ok(Some(template)) => match with_report_template(&task, &template) {
            Ok(brief) => brief,
            Err(error) => {
                eprintln!("frank-daemon: report template for kind {kind}: {error}");
                task
            }
        },
        Ok(None) => task,
        Err(error) => {
            eprintln!("frank-daemon: report template for kind {kind}: {error}");
            task
        }
    }
}

/// The report file a lane's settle saves, or `None` when `lanes.reportDir` is empty or the folder does
/// not resolve. `report` is the text the settle posted, unclipped. The lane's kind's template, when it
/// has one, names the headings the report lacks; a template that cannot be read is logged, and the
/// report is saved without that list.
pub fn report_file(
    orch: &Orch,
    settings: &Settings,
    agent_dir: &Path,
    lane: &str,
    report: &str,
) -> Option<ReportFile> {
    let lanes = settings.get::<LanesSettings>();
    if lanes.report_dir.is_empty() {
        return None;
    }
    let dir = match frank_fs::path_utils::expand_tilde(&lanes.report_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("frank-daemon: lane {lane} report folder {}: {error}", lanes.report_dir);
            return None;
        }
    };
    let row = orch.lane(lane)?;
    let kind = report_kind(row.deliverable.as_deref(), row.playbook.as_deref());
    let template = match kind.as_deref() {
        Some(kind) => match frank_settings::assets::seed_dir(settings)
            .map_err(|error| error.to_string())
            .and_then(|seed| report_template(&lanes, kind, agent_dir, &seed))
        {
            Ok(template) => template,
            Err(error) => {
                eprintln!("frank-daemon: lane {lane} report: {error}");
                None
            }
        },
        None => None,
    };
    let missing = template.map_or_else(Vec::new, |template| missing_headings(&template, report));
    let sha = row
        .head
        .clone()
        .map(|sha| ("head", sha))
        .or_else(|| row.start_head.clone().map(|sha| ("base", sha)));
    Some(ReportFile {
        dir,
        lane: lane.to_owned(),
        label: row.label.clone(),
        seat: row.seat.clone(),
        model: row.model.clone(),
        kind,
        sha,
        missing,
        report: report.to_owned(),
    })
}

/// Saves a settled lane's report file. Settle is the one writer of it. A failure is logged with its
/// path and does not fail the settle.
pub async fn save_report(file: ReportFile) {
    let lane = file.lane.clone();
    match tokio::task::spawn_blocking(move || write_report(&file)).await {
        Ok(Ok(())) => {}
        Ok(Err(message)) => eprintln!("frank-daemon: lane {lane} report file {message}"),
        Err(error) => eprintln!("frank-daemon: lane {lane} report writer did not finish: {error}"),
    }
}

/// Writes `file` as `<dir>/<date>-<label or lane id>/report.md`. A rerun of the same lane overwrites
/// its own file; when the folder's file belongs to another lane, this one goes to a folder that also
/// carries its lane id, and is refused when that folder belongs to another lane too. Returns the
/// failure text, which names the path.
fn write_report(file: &ReportFile) -> Result<(), String> {
    let date = chrono::Utc::now().format("%Y-%m-%d");
    let name = file.label.as_deref().filter(|label| !label.is_empty()).unwrap_or(&file.lane);
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    let mut folder = file.dir.join(format!("{date}-{slug}"));
    let mut path = folder.join(REPORT_FILE);
    if owned_by_other_lane(&path, &file.lane) {
        folder = file.dir.join(format!("{date}-{slug}-{}", file.lane));
        path = folder.join(REPORT_FILE);
        if owned_by_other_lane(&path, &file.lane) {
            return Err(format!("{}: another lane's report is there; this one is not saved", path.display()));
        }
    }
    std::fs::create_dir_all(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    std::fs::write(&path, render_report(file)).map_err(|error| format!("{}: {error}", path.display()))
}

/// Whether the report file at `path` names a lane other than `lane` in its front matter. A file that
/// cannot be read is not another lane's: the write that follows reports the failure.
fn owned_by_other_lane(path: &Path, lane: &str) -> bool {
    match std::fs::read_to_string(path) {
        Ok(text) => !text.lines().any(|line| line == format!("lane: {lane}")),
        Err(_) => false,
    }
}

/// The report file's text: the front matter block, then the report byte for byte.
fn render_report(file: &ReportFile) -> String {
    let mut text = format!(
        "---\nlane: {}\nlabel: {}\nseat: {}\nmodel: {}\nkind: {}\n",
        file.lane,
        file.label.as_deref().unwrap_or_default(),
        file.seat,
        file.model.as_deref().unwrap_or_default(),
        file.kind.as_deref().unwrap_or_default(),
    );
    if let Some((name, sha)) = &file.sha {
        text.push_str(&format!("{name}: {sha}\n"));
    }
    let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    text.push_str(&format!("time: {time}\n"));
    if !file.missing.is_empty() {
        text.push_str(&format!("missing: {}\n", file.missing.join(", ")));
    }
    text.push_str("---\n");
    text.push_str(&file.report);
    text
}
