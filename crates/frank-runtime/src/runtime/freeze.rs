//! `/freeze`: the directory this session's file tools may write, recorded in the session log.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use frank_machine::host::HostSpec;
use frank_rpc::commands::stdio::freeze::Freeze;
use frank_sandbox::WriteLimit;
use frank_session::session::store::{SessionManager, WRITE_LIMIT};
use frank_settings::tools::ToolsSettings;

use super::Chat;

/// The handle for a session being opened, holding the limit its log records. A relative record is
/// under `cwd`; a directory that is gone stays in force.
pub(super) fn restored(session: &SessionManager, cwd: &Path) -> Result<WriteLimit> {
    let limit = WriteLimit::default();
    if let Some(dir) = session.write_limit()? {
        // `components` drops the `.` a record of the cwd itself leaves behind.
        limit.set(Some(
            std::fs::canonicalize(cwd)?.join(dir).components().collect(),
        ));
    }
    Ok(limit)
}

/// `dir` as the log keeps it: relative to `cwd` when inside it (`.` for `cwd`), else absolute.
fn portable(dir: &Path, cwd: &Path) -> Result<String> {
    let kept = match dir.strip_prefix(cwd) {
        Ok(rest) if rest.components().next().is_none() => Path::new("."),
        Ok(rest) => rest,
        Err(_) => dir,
    };
    kept.to_str()
        .map(str::to_owned)
        .with_context(|| format!("/freeze: {} is not UTF-8", dir.display()))
}

impl Chat {
    /// Shows, sets or lifts the write limit, and returns the one in force afterwards. The session
    /// log is written first, so a failed write changes nothing.
    pub fn limit_writes(&self, op: Freeze) -> Result<Option<String>> {
        match op {
            Freeze::Show => {}
            Freeze::Set { dir } => {
                self.ensure_local_writes()?;
                let cwd = std::fs::canonicalize(&self.cwd)?;
                let named: PathBuf = cwd.join(frank_fs::path_utils::expand_path(&dir)?);
                let target = std::fs::canonicalize(&named)
                    .with_context(|| format!("/freeze: {} does not exist", named.display()))?;
                ensure!(
                    target.is_dir(),
                    "/freeze: {} is not a directory",
                    target.display()
                );
                self.record_write_limit(Some(&portable(&target, &cwd)?))?;
                self.write_limit.set(Some(target));
            }
            Freeze::Off => {
                if self.write_limit.get().is_some() {
                    self.record_write_limit(None)?;
                    self.write_limit.set(None);
                }
            }
        }
        Ok(self.write_limit.get().map(|dir| dir.display().to_string()))
    }

    fn record_write_limit(&self, dir: Option<&str>) -> Result<()> {
        self.append_custom(WRITE_LIMIT, &serde_json::json!({ "dir": dir }).to_string())
    }

    /// The sandbox judges local paths only, so a `write` or `edit` tool on a guest would not be limited.
    fn ensure_local_writes(&self) -> Result<()> {
        let generation = self.shared.generation();
        let tools = generation.settings().get::<ToolsSettings>();
        for tool in [&tools.write, &tools.edit] {
            let own = tool.host.trim();
            let host = if own.is_empty() { &tools.host } else { own };
            ensure!(
                HostSpec::parse(host)?.is_local(),
                "/freeze: the limit only covers files on this machine, and write or edit runs on {host}, so it would not be enforced"
            );
        }
        Ok(())
    }
}
