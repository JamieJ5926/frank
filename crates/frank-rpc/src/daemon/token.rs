//! The host token: the bearer credential a connection on a listener that is not the local Unix
//! socket presents. The daemon checks this token on a TCP listener (`daemon.listen`), and
//! [`tokens_match`] is the one comparison.
//!
//! The file is the source of truth, not the daemon's memory: the daemon reads it on each remote
//! hello, so `frank host token --rotate` reaches the next connection without a new op. Its name
//! comes from `daemon.tokenFile`, the same rule `daemon.rootsFile` follows.
//!
//! Source: dsh `packages/host/webserver/src/index.ts:290-300` for the one-gate rule. The file
//! itself has no donor: it is the owner-only file `frank-rpc::daemon::lock` writes, with a
//! credential in it instead of a lock.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Bytes of entropy behind one token. 32 bytes make 64 hex characters, which is the shape
/// `frank host token` prints.
const TOKEN_BYTES: usize = 32;

/// A token file inside the daemon directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFile {
    path: PathBuf,
}

impl TokenFile {
    /// The token file named `name` inside `dir`.
    pub fn new(dir: &Path, name: &str) -> Self {
        Self {
            path: dir.join(name),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The token on disk, or `None` when no file exists yet.
    pub fn read(&self) -> io::Result<Option<String>> {
        let mut text = String::new();
        match File::open(&self.path) {
            Ok(mut file) => {
                file.read_to_string(&mut text)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(context(&self.path, error)),
        }
        let token = text.trim().to_owned();
        if token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("token file {} is empty", self.path.display()),
            ));
        }
        Ok(Some(token))
    }

    /// The token, minting the file owner-only when it does not exist. Every caller converges on
    /// one file: a `host token` minted before the first daemon start is the one the daemon serves.
    pub fn ensure(&self) -> io::Result<String> {
        if let Some(token) = self.read()? {
            return Ok(token);
        }
        let token = random_hex()?;
        // The token is written whole to a staged file, then linked into place: the path never
        // exists with a partial token, and a link fails when another caller already linked one.
        let mut staged = self.path.clone().into_os_string();
        staged.push(format!(".{}.tmp", random_hex()?));
        let staged = PathBuf::from(staged);
        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staged)?;
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()
        })();
        let linked = written.and_then(|()| std::fs::hard_link(&staged, &self.path));
        let _ = std::fs::remove_file(&staged);
        match linked {
            Ok(()) => Ok(token),
            // Two callers minted at once: the one whose link lost reads the winner.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.read()?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("token file {} vanished", self.path.display()),
                    )
                })
            }
            Err(error) => Err(context(&self.path, error)),
        }
    }

    /// Replace the token with a fresh one and return it. The write lands through a temporary file
    /// and a rename, so a reader never sees a half-written token.
    pub fn rotate(&self) -> io::Result<String> {
        let token = random_hex()?;
        let mut sibling = self.path.clone().into_os_string();
        sibling.push(".tmp");
        let sibling = PathBuf::from(sibling);
        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&sibling)?;
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            std::fs::rename(&sibling, &self.path)
        })();
        match written {
            Ok(()) => Ok(token),
            Err(error) => {
                let _ = std::fs::remove_file(&sibling);
                Err(context(&self.path, error))
            }
        }
    }
}

/// True when `presented` is the `expected` token. The comparison reads every byte of the longer
/// side, so the time it takes does not show where the first mismatch sits. An empty `expected`
/// never matches.
pub fn tokens_match(presented: &str, expected: &str) -> bool {
    let (presented, expected) = (presented.as_bytes(), expected.as_bytes());
    let mut diff = presented.len() ^ expected.len();
    for at in 0..presented.len().max(expected.len()) {
        let a = presented.get(at).copied().unwrap_or(0);
        let b = expected.get(at).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0 && !expected.is_empty()
}

/// `TOKEN_BYTES` of OS entropy, as lowercase hex: 64 characters, the shape of a token.
pub fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    // SAFETY: `bytes` is a live buffer and its length is within getentropy's 256-byte cap.
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token = String::with_capacity(TOKEN_BYTES * 2);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

fn context(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("token file {}: {error}", path.display()),
    )
}
