// Source: cd5a1377ec8:crates/frank-cli/src/commands/backup.rs
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::backup::BackupSettings;

use crate::args::BackupCmd;
use crate::exit::exit_code;

/// Runs `frank backup`, `frank backup --to PATH` or `frank backup verify --to PATH`. The copy and
/// the check read whole files, so they run on a blocking thread, off the async runtime. Exit 0 on
/// success; a failed check exits 1 after listing its mismatches.
pub(crate) async fn run(
    to: &Option<PathBuf>,
    dry_run: bool,
    allow_same_device: bool,
    cmd: &Option<BackupCmd>,
) -> ExitCode {
    match (cmd, to) {
        (Some(BackupCmd::Verify { to, quick }), _) => verify(to, *quick).await,
        (None, Some(to)) => copy(to, dry_run, allow_same_device).await,
        (None, None) => exit_code::<&str>(Err("frank backup needs --to PATH")),
    }
}

/// The agent dir and the backup settings, read the way `frank judge` reads them: `Setup::load`
/// with no session, so the global and project layers resolve as they do there.
fn load() -> Result<(PathBuf, BackupSettings)> {
    let setup = Setup::load(None)?;
    let settings = setup.loaded.settings.get::<BackupSettings>().clone();
    Ok((setup.agent_dir, settings))
}

async fn copy(to: &Path, dry_run: bool, allow_same_device: bool) -> ExitCode {
    let (agent, settings) = match load() {
        Ok(loaded) => loaded,
        Err(error) => return exit_code::<String>(Err(format!("{error:#}"))),
    };
    let to = to.to_owned();
    let copied = tokio::task::spawn_blocking(move || {
        let mut progress = |line: &str| {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        };
        frank_diagnostics::backup::run(
            &to,
            &agent,
            &settings,
            dry_run,
            allow_same_device,
            &mut progress,
        )
    })
    .await;
    match copied {
        Ok(Ok(report)) => {
            let mut out = std::io::stdout();
            // Written to the stream, not `println!`, which panics when a hung-up tty refuses it.
            let _ = writeln!(
                out,
                "backup to {}: {} copied, {} up to date, {} excluded",
                report.dest.display(),
                report.files_copied,
                report.files_up_to_date,
                report.files_excluded
            );
            let _ = writeln!(
                out,
                "bytes: {} copied, {} skipped",
                report.bytes_copied, report.bytes_skipped
            );
            let _ = write!(out, "elapsed: {:.2}s", report.elapsed.as_secs_f64());
            if report.dry_run {
                let _ = write!(out, " (dry run, nothing copied)");
            }
            let _ = writeln!(out);
            for rel in &report.missing {
                let _ = writeln!(
                    out,
                    "{rel}: missing (removed while the backup ran, skipped)"
                );
            }
            for rel in &report.changed {
                let _ = writeln!(
                    out,
                    "{rel}: changed during the run, left for the next backup"
                );
            }
            for line in report.left.iter().take(20) {
                let _ = writeln!(out, "{line}");
            }
            if report.left.len() > 20 {
                let _ = writeln!(out, "{} more", report.left.len() - 20);
            }
            if report.left.is_empty() {
                if report.dry_run {
                    let _ = writeln!(out, "backup complete (dry run, nothing copied)");
                } else {
                    let _ = writeln!(out, "backup complete");
                }
                ExitCode::SUCCESS
            } else {
                let _ = writeln!(out, "backup incomplete: {} entries left", report.left.len());
                ExitCode::FAILURE
            }
        }
        Ok(Err(error)) => exit_code::<String>(Err(format!("{error:#}"))),
        Err(error) => exit_code::<String>(Err(error.to_string())),
    }
}

/// The agent dir alone, read from the app config as `chan pairing` reads it: the full setup
/// opens the hub, which creates a directory under the agent dir, and a check must write nothing.
fn agent_dir() -> Result<PathBuf> {
    let app = frank_config::app::load(|_| Ok(()))?;
    frank_config::app::process_agent_dir(&app)
}

async fn verify(to: &Path, quick: bool) -> ExitCode {
    let agent = match agent_dir() {
        Ok(agent) => agent,
        Err(error) => return exit_code::<String>(Err(format!("{error:#}"))),
    };
    let to = to.to_owned();
    let checked = tokio::task::spawn_blocking(move || {
        let mut progress = |line: &str| {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        };
        frank_diagnostics::backup::verify(&to, &agent, quick, &mut progress)
    })
    .await;
    match checked {
        Ok(Ok(report)) => {
            let mut out = std::io::stdout();
            for line in report.mismatches.iter().take(20) {
                let _ = writeln!(out, "{line}");
            }
            if report.mismatches.len() > 20 {
                let _ = writeln!(out, "{} more", report.mismatches.len() - 20);
            }
            for line in report.not_yet.iter().take(20) {
                let _ = writeln!(out, "{line}");
            }
            if report.not_yet.len() > 20 {
                let _ = writeln!(out, "{} more not yet backed up", report.not_yet.len() - 20);
            }
            let oldest = match report.oldest_read {
                Some(at) => {
                    let secs = (chrono::Utc::now().timestamp() - at).max(0);
                    format!("{:.1} days ago", secs as f64 / 86400.0)
                }
                None => "none".to_string(),
            };
            // The last line says what was checked, so `backup ok` claims no more than that.
            let checked = format!(
                "read now: {} files; taken on trust: {} files; oldest full read: {oldest}",
                report.read, report.trusted
            );
            if report.mismatches.is_empty() {
                // `tools/offdisk-backup.py` matches this whole line.
                let _ = writeln!(
                    out,
                    "backup ok: {} files, {} bytes",
                    report.files, report.bytes
                );
                let _ = writeln!(out, "{checked}");
                ExitCode::SUCCESS
            } else {
                // One line: a caller that reports the last line must see the failure.
                let _ = writeln!(
                    out,
                    "backup check failed: {} mismatches; {checked}",
                    report.mismatches.len()
                );
                ExitCode::FAILURE
            }
        }
        Ok(Err(error)) => exit_code::<String>(Err(format!("{error:#}"))),
        Err(error) => exit_code::<String>(Err(error.to_string())),
    }
}
