//! The immediate land-queue trigger: a head that just got a PASS is handed to the project's
//! `task.readyRescueScript` at once instead of waiting for its timer tick. The script applies
//! the review and verify gate itself, so nothing here re-derives it.

use std::path::Path;
use std::time::Duration;

use frank_settings::task::TaskSettings;
use rusqlite::{Connection, OptionalExtension, params};

/// The most each script call may take before its process group is killed.
const SCRIPT_TIMEOUT_SECS: u64 = 60;

/// Runs `task.readyRescueScript --head <sha> --queue` in the project of `repo_dir`, unless that
/// project sets no such script or `task.landQueueScript`, or the land queue already holds `sha`.
/// Blocks for up to two script timeouts. A failure, including a set script that names no file, is
/// logged and left to the lander's next pass, which runs the same script over the last hours and
/// takes up what this trigger missed. `agent_dir` supplies the global settings layer.
pub fn queue_ready_head(agent_dir: &Path, repo_dir: &Path, sha: &str) {
    if sha.is_empty() {
        return;
    }
    let root = frank_rpc::project::project_root(repo_dir);
    let task = match task_settings(agent_dir, &root) {
        Ok(task) => task,
        Err(error) => {
            eprintln!("frank: queue trigger for {sha}: settings: {error:#}");
            return;
        }
    };
    if task.ready_rescue_script.is_empty() || task.land_queue_script.is_empty() {
        return;
    }
    let script = root.join(&task.ready_rescue_script);
    if !script.is_file() {
        eprintln!(
            "frank: queue trigger for {sha}: task.readyRescueScript: no file at {}",
            script.display()
        );
        return;
    }
    let run = |script: &Path, args: &str| {
        let quote = |text: &str| format!("'{}'", text.replace('\'', r"'\''"));
        let command = format!("exec python3 {} {args}", quote(&script.to_string_lossy()));
        frank_settings::run_shell(
            &command,
            Some(&root),
            Duration::from_secs(SCRIPT_TIMEOUT_SECS),
        )
    };
    let sha = sha.to_ascii_lowercase();
    if !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return;
    }
    let land_queue = root.join(&task.land_queue_script);
    let list = match run(&land_queue, "list") {
        Ok(list) => list,
        Err(error) => {
            eprintln!(
                "frank: queue trigger for {sha}: task.landQueueScript {} list: {error}",
                land_queue.display()
            );
            return;
        }
    };
    let held = list.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let state = fields.next();
        matches!(state, Some("queued" | "batched" | "held" | "landed"))
            && fields.nth(1).is_some_and(|row| {
                row.len().min(sha.len()) >= 7 && (row.starts_with(&sha) || sha.starts_with(row))
            })
    });
    if held {
        return;
    }
    if let Err(error) = run(&script, &format!("--head {sha} --queue")) {
        eprintln!("frank: queue trigger for {sha}: task.readyRescueScript: {error}");
    }
}

/// The `[task]` settings of the project at `root`: the global layer under `agent_dir`, then the
/// project's own, the same project file whose scripts this trigger ran before they were keys.
fn task_settings(agent_dir: &Path, root: &Path) -> anyhow::Result<TaskSettings> {
    let app = frank_config::app::load_embedded(|_| Ok(()))?;
    let project = root.join(app.project_config_dir).join(frank_settings::FILE);
    let loaded = frank_settings::load(&agent_dir.join(frank_settings::FILE), &project, true)?;
    Ok(loaded.settings.get::<TaskSettings>().clone())
}

/// The head of `lane`'s newest `review_runs` row when its recorded verdict is PASS. The stored
/// verdict already reads FAIL for a PASS with blocking findings (`verdict_of_signals`).
pub fn review_pass_head(conn: &Connection, lane: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT head_sha, verdict_line FROM review_runs WHERE lane = ?1 \
             ORDER BY started_ms DESC, id DESC LIMIT 1",
            params![lane],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(head, line)| {
        let word = frank_session::session::lane_report::verdict_of_recorded(&line?)?;
        head.filter(|_| word == "PASS")
    }))
}

/// The head of `lane`'s newest `verdict` row when its pass is 1 (PASS) and its sha is non-empty.
pub fn verdict_pass_head(conn: &Connection, lane: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT sha, pass FROM verdict WHERE lane = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
            params![lane],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(sha, pass)| (pass == Some(1) && !sha.is_empty()).then_some(sha)))
}
