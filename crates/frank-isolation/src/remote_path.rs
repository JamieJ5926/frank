//! `[user@]host:/absolute/path`, the one remote-location syntax the isolation
//! backend speaks. Parsing is purely lexical: no DNS, no connection, no
//! filesystem access.

use std::fmt;

/// `user@host:/absolute/path`.
///
/// The `user@` part is required and the path after the colon MUST be
/// absolute. That combination keeps the syntax unambiguous: a bare
/// `host:/path` cannot be told apart from a Windows drive-letter path, so it
/// is not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    user: String,
    host: String,
    path: String,
}

impl RemoteSpec {
    /// Parse `user@host:/absolute/path`. Returns `None` for anything else,
    /// including a local path, so callers can branch without a second
    /// heuristic.
    pub fn parse(s: &str) -> Option<Self> {
        let (head, path) = s.split_once(':')?;
        if !path.starts_with('/') || path.contains('\0') {
            return None;
        }
        let (user, host) = head.split_once('@')?;
        if user.is_empty() || host.is_empty() {
            return None;
        }
        // ssh and rsync read a leading dash in the destination as an option.
        if user.starts_with('-') || !is_token(user) || !is_token(host) {
            return None;
        }
        let path = normalize_remote(path)?;
        Some(Self {
            user: user.to_string(),
            host: host.to_string(),
            path,
        })
    }

    /// Absolute remote directory, lexically normalized.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The `user@host` ssh destination.
    pub fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// Lexical join that refuses to leave the root. `..` is resolved by
    /// popping, absolute paths are rejected, and the result must stay under
    /// [`Self::path`].
    ///
    /// There is no symlink check: the guest is not statable from here without
    /// a round trip, so callers that need one must run it remotely.
    pub fn join(&self, rel: &str) -> Option<String> {
        if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
            return None;
        }
        let mut out: Vec<&str> = Vec::new();
        for part in rel.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    out.pop()?;
                }
                other => out.push(other),
            }
        }
        let mut joined = self.path.clone();
        if !joined.ends_with('/') {
            joined.push('/');
        }
        joined.push_str(&out.join("/"));
        if !(joined == self.path || joined.starts_with(&format!("{}/", self.path))) {
            return None;
        }
        Some(joined)
    }
}

impl fmt::Display for RemoteSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}:{}", self.user, self.host, self.path)
    }
}

fn is_token(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// Normalize an absolute remote posix path: collapse `//`, drop `.`, and
/// resolve `..` lexically. Returns `None` if `..` would escape above `/`.
pub fn normalize_remote(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            other => out.push(other),
        }
    }
    let mut joined = String::from("/");
    joined.push_str(&out.join("/"));
    Some(joined)
}
