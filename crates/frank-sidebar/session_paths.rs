//! Source: crates/frank-sidebar/vendor/frank_session/src/sessions.rs
//! Session directory layout: where `*.jsonl` session files live.
//!
//! Backward compat: single-file JSONL sessions load unchanged. This module
//! only resolves *which* file to read/write, never the bytes inside. The
//! JSONL format stays owned by `store.rs` (`Session::{save, load}`), which
//! preserves the raw prefix byte-for-byte and writes atomically
//! (temp-then-rename). Nothing here may serialize or parse events.
//!
//! Layout:
//! - [`sessions_dir`] — `$FRANK_SESSIONS_DIR` (non-blank, `~/` expanded),
//!   else a per-project directory under `~/.frank/projects`.
//! - [`session_path`] — `dir` + sanitized stem + `.jsonl`; traversal and
//!   separators are rejected, never stripped.

use std::io;
use std::path::{Path, PathBuf};

/// Maximum session-stem length in bytes.
///
/// Stems are ASCII by construction (see [`sanitize_session_name`]), so bytes
/// and chars coincide.
pub const MAX_SESSION_NAME_LEN: usize = 128;

/// File extension (without dot) appended by [`session_path`].
pub const SESSION_EXTENSION: &str = "jsonl";

/// Resolve the production sessions directory.
///
/// Explicit `FRANK_SESSIONS_DIR` wins. Otherwise sessions are scoped by the
/// caller's project root below the user's Frank state directory.
pub fn sessions_dir(cwd: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("FRANK_SESSIONS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    project_sessions_dir(cwd)
}

fn project_sessions_dir(cwd: &Path) -> PathBuf {
    let project = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let key = project_key(&project);
    let base = home_dir()
        .map(|home| home.join(".frank"))
        .unwrap_or_else(|| PathBuf::from(".frank"));
    base.join("projects").join(key).join("sessions")
}

fn project_key(path: &Path) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Validate a user-supplied session name, returning the canonical stem.
///
/// Rules: non-empty, at most [`MAX_SESSION_NAME_LEN`] bytes, ASCII
/// alphanumerics plus `-`/`_` only, at least one alphanumeric, no leading
/// `.` (hides dotfiles and `store.rs` atomic tmp siblings), and an explicit
/// reject of `..`, `/`, `\`, and NUL so traversal fails with a clear
/// message rather than the charset error. A single trailing `.jsonl` is
/// accepted and stripped (`"run1.jsonl"` -> `"run1"`); anything else
/// containing a dot is rejected.
///
/// Rejects (returns `Err`) rather than stripping: silently rewriting
/// `"../x"` to `"x"` would map two names onto one file.
pub fn sanitize_session_name(name: &str) -> io::Result<String> {
    let stem = name.strip_suffix(".jsonl").unwrap_or(name);
    if stem.is_empty() {
        return Err(invalid("session name is empty"));
    }
    if stem.len() > MAX_SESSION_NAME_LEN {
        return Err(invalid(format!(
            "session name exceeds {MAX_SESSION_NAME_LEN} bytes"
        )));
    }
    if stem == "." || stem == ".." || stem.contains("..") {
        return Err(invalid(format!("session name rejects '..': {name:?}")));
    }
    if stem.contains('/') || stem.contains('\\') || stem.contains('\0') {
        return Err(invalid(format!(
            "session name rejects path separators: {name:?}"
        )));
    }
    if stem.starts_with('.') {
        return Err(invalid(format!(
            "session name must not start with '.': {name:?}"
        )));
    }
    let mut has_alnum = false;
    for b in stem.bytes() {
        if b.is_ascii_alphanumeric() {
            has_alnum = true;
        } else if b != b'-' && b != b'_' {
            return Err(invalid(format!(
                "session name allows alnum, '-', '_' only: {name:?}"
            )));
        }
    }
    if !has_alnum {
        return Err(invalid(format!(
            "session name needs at least one alphanumeric: {name:?}"
        )));
    }
    Ok(stem.to_string())
}

/// Map an opaque non-empty UTF-8 id to one bounded filesystem component.
///
/// Session ids accepted verbatim by `sanitize_session_name` keep their exact
/// filename. Anything outside that safe alphabet maps to a reserved,
/// dot-prefixed key whose SHA-256 digest stays bounded: [`sanitize_session_name`]
/// rejects leading dots and ids longer than 128 bytes anyway, so no
/// verbatim legacy filename can collide with one of these hashed keys.
pub fn session_key(session_id: &str) -> io::Result<String> {
    if session_id.is_empty() {
        return Err(invalid("session id is empty"));
    }
    if sanitize_session_name(session_id).is_ok_and(|clean| clean == session_id) {
        return Ok(session_id.to_owned());
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(session_id.as_bytes());
    let mut key = String::with_capacity(HASHED_KEY_LEN);
    key.push_str(HASHED_KEY_PREFIX);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut key, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(key)
}

/// Reserved prefix for hashed opaque-id journal keys.
pub const HASHED_KEY_PREFIX: &str = ".id-";
/// Exact length of `HASHED_KEY_PREFIX` plus 64 lowercase hex digest bytes.
pub const HASHED_KEY_LEN: usize = 4 + 64;

/// Join `dir` with the sanitized stem plus `.jsonl`.
///
/// Returns `Err` for anything [`sanitize_session_name`] rejects, so
/// `session_path(dir, "../evil")` and `session_path(dir, "a/b")` can
/// never escape `dir`.
pub fn session_path(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let clean = sanitize_session_name(name)?;
    Ok(dir.join(format!("{clean}.{SESSION_EXTENSION}")))
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if p == "~" && let Some(home) = home_dir() {
        return home;
    }
    PathBuf::from(p)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .filter(|p| !p.as_os_str().is_empty())
}
