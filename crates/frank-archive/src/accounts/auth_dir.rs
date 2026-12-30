//! Reads the login files under an `authDir` directory: one account per `*.json` file at any depth,
//! in file-name order. A file that cannot serve is a warning and is skipped. The directory is only
//! read, never written.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::credentials::auth_file;

/// The accounts the directory names, and one warning for each file that was skipped.
pub fn load(dir: &Path) -> Result<(Vec<AccountRow>, Vec<String>)> {
    match std::fs::metadata(dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let warning = format!(
                "frank: warning: auth directory {} does not exist; no accounts come from it",
                dir.display()
            );
            return Ok((Vec::new(), vec![warning]));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading auth directory {}", dir.display()));
        }
    }
    let mut files = Vec::new();
    collect(dir, &mut files)?;
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));

    let mut rows: Vec<AccountRow> = Vec::new();
    let mut warnings = Vec::new();
    for path in files {
        let row = match account_of(&path) {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            Err(error) => {
                warnings.push(format!(
                    "frank: warning: auth file {}: {error:#}; skipped",
                    path.display()
                ));
                continue;
            }
        };
        if let Some(first) = rows.iter().find(|kept| kept.label == row.label) {
            let first = login_path(first);
            warnings.push(format!(
                "frank: warning: account label '{}' is claimed by {first} and {}; keeping {first}",
                row.label,
                login_path(&row)
            ));
            continue;
        }
        rows.push(row);
    }
    Ok((rows, warnings))
}

/// The login file a row was read from, for messages. Rows from this module are always login files.
pub fn login_path(row: &AccountRow) -> String {
    match &row.credential {
        AccountCredential::LoginFile { path } => path.display().to_string(),
        AccountCredential::Command { .. }
        | AccountCredential::Stored { .. }
        | AccountCredential::Env { .. } => {
            "an auth directory".to_owned()
        }
        AccountCredential::Oauth { .. } => {
            unreachable!("auth_dir::load builds only LoginFile rows; account_of never emits Oauth")
        }
    }
}

/// Every `*.json` file under `dir`, at any depth. A symlinked directory is not followed.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
        .with_context(|| format!("reading auth directory {}", dir.display()))?;
    for entry in entries {
        let path = entry.path();
        let kind = entry
            .file_type()
            .with_context(|| format!("reading {}", path.display()))?;
        if kind.is_dir() {
            collect(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "json") {
            files.push(path);
        }
    }
    Ok(())
}

/// The account a login file names, or `None` when the operator disabled it.
fn account_of(path: &Path) -> Result<Option<AccountRow>> {
    let login = auth_file::login_account(path)?;
    if login.disabled {
        return Ok(None);
    }
    auth_file::access_token(path)?;
    let label = login.label.unwrap_or_else(|| {
        path.file_stem()
            .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
    });
    Ok(Some(AccountRow {
        label,
        provider: login.provider.to_owned(),
        credential: AccountCredential::LoginFile {
            path: path.to_path_buf(),
        },
        usage_limit_tokens: None,
        disabled_until: None,
        balance: false,
        low_balance_usd: None,
        low_usage_percent: None,
    }))
}
