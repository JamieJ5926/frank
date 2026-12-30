//! One login per file under `<agent_dir>/oauth`. The file holds a refresh token, so the directory
//! is 0700 and the file 0600. A write goes to a temp file beside the target and renames over it,
//! so a crash leaves the old login intact and never a half-written one. A read is capped at 64 KiB
//! so a stray file cannot exhaust memory.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const MAX_BYTES: u64 = 64 * 1024;

/// One stored login. It holds tokens, so it has no `Debug`.
pub struct StoredLogin {
    pub provider: String,
    pub label: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: i64,
    pub scopes: String,
    pub token_url: String,
    pub client_id: String,
    pub refresh_skew_secs: u64,
    pub account_email: Option<String>,
    pub account_uuid: Option<String>,
    pub account_id: Option<String>,
    /// Another machine shipped this login (`login_ship::receive`). It is never refreshed here.
    pub received: bool,
}

pub fn dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("oauth")
}

pub fn file_name(provider: &str, label: &str) -> String {
    format!("{provider}-{label}.json")
}

pub fn path(agent_dir: &Path, provider: &str, label: &str) -> PathBuf {
    dir(agent_dir).join(file_name(provider, label))
}

/// Unix milliseconds now.
pub fn now_ms() -> Result<i64> {
    crate::now_ms_signed()
}

/// The file shape. It is fixed by the store contract, which other tools read, so it is kept apart
/// from `StoredLogin`, whose field names are Rust's.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Disk {
    #[serde(rename = "type")]
    provider: String,
    label: String,
    access_token: String,
    #[serde(with = "blank_as_none")]
    refresh_token: Option<String>,
    expires_at: i64,
    scopes: String,
    token_url: String,
    client_id: String,
    refresh_skew_secs: u64,
    account: Account,
    /// Absent in files written before the field existed.
    #[serde(default, with = "blank_as_none")]
    account_id: Option<String>,
    /// Absent in files written before the field existed, which hold this machine's own logins.
    #[serde(default)]
    received: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    #[serde(with = "blank_as_none")]
    email: Option<String>,
    #[serde(with = "blank_as_none")]
    uuid: Option<String>,
}

/// A missing value is stored as `""`, the contract's placeholder, and read back as `None`.
mod blank_as_none {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(value.as_deref().unwrap_or(""))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.filter(|value| !value.is_empty()))
    }
}

impl From<&StoredLogin> for Disk {
    fn from(login: &StoredLogin) -> Self {
        Disk {
            provider: login.provider.clone(),
            label: login.label.clone(),
            access_token: login.access_token.clone(),
            refresh_token: login.refresh_token.clone(),
            expires_at: login.expires_at_ms,
            scopes: login.scopes.clone(),
            token_url: login.token_url.clone(),
            client_id: login.client_id.clone(),
            refresh_skew_secs: login.refresh_skew_secs,
            account: Account {
                email: login.account_email.clone(),
                uuid: login.account_uuid.clone(),
            },
            account_id: login.account_id.clone(),
            received: login.received,
        }
    }
}

impl From<Disk> for StoredLogin {
    fn from(disk: Disk) -> Self {
        StoredLogin {
            provider: disk.provider,
            label: disk.label,
            access_token: disk.access_token,
            refresh_token: disk.refresh_token,
            expires_at_ms: disk.expires_at,
            scopes: disk.scopes,
            token_url: disk.token_url,
            client_id: disk.client_id,
            refresh_skew_secs: disk.refresh_skew_secs,
            account_email: disk.account.email,
            account_uuid: disk.account.uuid,
            account_id: disk.account_id,
            received: disk.received,
        }
    }
}

/// Reads one login. serde's message is dropped on purpose, because it can echo a token.
pub fn read(path: &Path) -> Result<StoredLogin> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!(
            "{} is over 64 KiB, so it is not a login file",
            path.display()
        );
    }
    if bytes.trim_ascii().is_empty() {
        bail!("{} is empty", path.display());
    }
    let disk: Disk = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow!("{} is not a login file", path.display()))?;
    Ok(disk.into())
}

/// The login file's JSON for `login`: what a machine ships to a peer, which `decode` reads back.
pub fn encode(login: &StoredLogin) -> Result<String> {
    serde_json::to_string(&Disk::from(login)).context("encoding the login")
}

/// Reads a login from the JSON `encode` writes. serde's message is dropped, as in `read`, because it
/// can echo a token.
pub fn decode(json: &str) -> Result<StoredLogin> {
    let disk: Disk = serde_json::from_str(json).map_err(|_| anyhow!("not a login file"))?;
    Ok(disk.into())
}

/// Writes one login atomically. The directory is created 0700 and the file is 0600 from its first
/// byte, because the mode is set at creation rather than after the write.
pub fn write(path: &Path, login: &StoredLogin) -> Result<()> {
    let json = serde_json::to_vec_pretty(&Disk::from(login)).context("encoding the login")?;
    write_private(path, &json)
}

/// Writes `bytes` to `path` atomically, with the same 0700 directory and 0600 file as `write`.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("the login path has no directory")?;
    create_private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .context("the login path has no file name")?;
    let tmp = dir.join(format!(
        ".{}.{:016x}.tmp",
        name.to_string_lossy(),
        rand::random::<u64>()
    ));
    let result = write_tmp(&tmp, path, bytes);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

fn write_tmp(tmp: &Path, target: &Path, json: &[u8]) -> Result<()> {
    let mut file = create_private_new(tmp)?;
    file.write_all(json)?;
    file.sync_all()?;
    fs::rename(tmp, target)?;
    Ok(())
}

/// Creates `path` and fails if it exists. The file is opened for writing and holds no data yet.
fn create_private_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Creates `path` and any missing parents. An existing directory is not an error.
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}
