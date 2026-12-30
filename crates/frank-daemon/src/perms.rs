//! The daemon's own files are owner-only: another local user must not read the token, drive the socket,
//! or write beside them. A mode the filesystem will not take refuses the start instead of being logged
//! and forgotten, because a socket or token another local user can reach is a security fault.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use frank_rpc::daemon::TokenFile;

/// Set `path` to `mode` and read it back, so a filesystem that ignores the change is an error and not a
/// warning. The caller adds the path; the message names the mode it wanted and the mode it got.
pub fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    let got = std::fs::metadata(path)?.permissions().mode() & 0o777;
    if got != mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the filesystem left mode {got:04o}, wanted {mode:04o}"),
        ));
    }
    Ok(())
}

/// Make the daemon's own files owner-only before it serves, and mint the token when this is the
/// first start. A mode the filesystem will not take is an error naming the path and the mode it
/// wanted, because a token or socket another local user can reach is a security fault.
pub fn harden_start_files(dir: &Path, token_file: &str) -> anyhow::Result<()> {
    restrict(dir, 0o700).map_err(|error| {
        anyhow::anyhow!("the daemon directory {} must be mode 0700: {error}", dir.display())
    })?;
    TokenFile::new(dir, token_file).ensure()?;
    let token = dir.join(token_file);
    restrict(&token, 0o600).map_err(|error| {
        anyhow::anyhow!("the token file {} must be mode 0600: {error}", token.display())
    })?;
    Ok(())
}
