use std::path::{Path, PathBuf};

/// Largest sun_path length, excluding the NUL: 103 on macOS, 107 elsewhere.
pub const SUN_PATH_MAX: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// The daemon control socket path, as the panel's session reader connects to it.
pub fn socket_path() -> anyhow::Result<PathBuf> {
    Ok(daemon_socket_path()?)
}

/// Returns `natural` when it fits SUN_PATH_MAX bytes. Otherwise returns a short
/// stable path under std::env::temp_dir(): `frank-<16 lowercase hex of FNV-1a 64
/// over the natural path bytes>.sock`. Errors (InvalidInput) when the short path
/// also does not fit.
pub fn fit_socket_path(natural: &Path) -> std::io::Result<PathBuf> {
    let natural_bytes = natural.as_os_str().as_encoded_bytes();
    if natural_bytes.len() <= SUN_PATH_MAX {
        return Ok(natural.to_path_buf());
    }
    let short = std::env::temp_dir().join(format!("frank-{:016x}.sock", fnv1a_64(natural_bytes)));
    let short_len = short.as_os_str().as_encoded_bytes().len();
    if short_len > SUN_PATH_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "unix socket path {} is {} bytes and too long; short fallback {} is {} bytes; SUN_PATH_MAX is {}",
                natural.display(),
                natural_bytes.len(),
                short.display(),
                short_len,
                SUN_PATH_MAX,
            ),
        ));
    }
    Ok(short)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes
        .iter()
        .fold(OFFSET_BASIS, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(PRIME))
}

/// The daemon control socket path, fitted to SUN_PATH_MAX (see `fit_socket_path`).
fn daemon_socket_path() -> std::io::Result<PathBuf> {
    daemon_socket_path_with(|name| std::env::var_os(name))
}

fn daemon_socket_path_with(
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> std::io::Result<PathBuf> {
    if let Some(path) = lookup("FRANK_DAEMON_SOCKET").filter(|value| !value.is_empty()) {
        return fit_socket_path(Path::new(&path));
    }

    let file = match lookup("FRANK_DAEMON_SOCKET_KEY").filter(|value| !value.is_empty()) {
        Some(value) => format!("daemon-{}.sock", socket_key_short(&value.to_string_lossy())),
        None => "daemon.sock".to_string(),
    };
    let dir = daemon_state_dir_with(&lookup)?;
    fit_socket_path(&dir.join(file))
}

/// The daemon state dir: FRANK_DAEMON_DIR, else $HOME/.frank/daemon.
fn daemon_state_dir_with(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> std::io::Result<PathBuf> {
    lookup("FRANK_DAEMON_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").filter(|value| !value.is_empty()).map(|home| PathBuf::from(home).join(".frank/daemon")))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "FRANK_DAEMON_DIR or HOME must be set to resolve the Frank daemon socket",
            )
        })
}

/// The one sanitizer for daemon socket keys: keeps only `[A-Za-z0-9_-]`,
/// takes twelve characters, and falls back to `key` when nothing survives.
fn socket_key_short(raw: &str) -> String {
    let key: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(12)
        .collect();
    if key.is_empty() {
"key".to_string()
    } else {
        key
    }
}
