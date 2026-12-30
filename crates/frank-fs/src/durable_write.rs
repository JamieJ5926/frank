//! The one durable file write. The temp file sits beside the target, because `rename` is atomic only
//! inside one filesystem.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::path_utils::resolve_existing_prefix;

/// Replaces the file at `path` with `bytes`. A crash mid-write leaves the old file whole, and the
/// new file keeps the old file's permissions.
pub fn durable_write(path: &Path, bytes: &[u8]) -> Result<()> {
    durable_write_with(path, |file| Ok(file.write_all(bytes)?))
}

/// Replaces the file with the same guarantees as [`durable_write`], but owner-only: the new file is
/// created 0600 and the old file's mode is not copied. A symbolic link or a non-regular file at
/// `path` is refused before any temp file is made, and the rename goes to `path` as given.
///
/// See [`durable_write_with_private`] to write via a closure.
pub fn durable_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    durable_write_with_private(path, |file| Ok(file.write_all(bytes)?))
}

/// Replaces the file at `path` with whatever `write` puts in the new temp file, with the same
/// guarantees as [`durable_write`]. The closure writes the temp file, and the rest is durable_write.
pub fn durable_write_with(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    replace(path, write, true, false).and_then(DirFlush::run)
}

/// A file already renamed into place whose directory is not flushed yet, so a power loss can still
/// bring the old file back. It holds the renamed file's path; a default value holds nothing to
/// flush.
#[must_use = "the rename is not on disk until `run` flushes its directory"]
#[derive(Debug, Default)]
pub struct DirFlush(Option<PathBuf>);

impl DirFlush {
    /// Flushes the directory, as [`durable_write`] does before it returns.
    pub fn run(self) -> Result<()> {
        let Some(target) = self.0 else {
            return Ok(());
        };
        sync_dir(parent_dir(&target)).with_context(|| format!("writing {}", target.display()))
    }
}

/// [`durable_write`] up to its last step: the new file is flushed and renamed over `path`, and the
/// caller flushes the directory with [`DirFlush::run`] before it says the write is on disk.
pub fn durable_write_deferred(path: &Path, bytes: &[u8]) -> Result<DirFlush> {
    replace(path, |file| Ok(file.write_all(bytes)?), true, false)
}

/// Same guarantees as [`durable_write_private`]: the new file is owner-only (0600), a link or a
/// non-regular target is refused, and the old file's mode is not copied. Callers with a byte slice
/// can use [`durable_write_private`] directly.
pub fn durable_write_with_private(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    replace(path, write, true, true).and_then(DirFlush::run)
}

/// Replaces the file at `path` with `bytes` as [`durable_write`] does, but without flushing the
/// file or its directory. A process crash leaves the old file or the new one whole. A power loss
/// can leave the new file empty or missing, so use this only for state a reader can lose safely.
pub fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, |file| Ok(file.write_all(bytes)?), false, false).map(|_| ())
}

/// Replaces the file at `path` with `bytes` as [`atomic_replace`] does, but owner-only: the new file
/// is created `0600`, the old file's mode is not copied, and a link or a non-regular target is
/// refused. The missing parent chain is created `0700`.
pub fn atomic_replace_private(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, |file| Ok(file.write_all(bytes)?), false, true).map(|_| ())
}

/// Publishes `temp`, a file already written beside `target` (a SQLite copy, say), as the new
/// `target`: `temp` is flushed, renamed over `target` and the directory is flushed, as
/// [`durable_write`] does after its own write.
pub fn publish_file(temp: &Path, target: &Path) -> Result<()> {
    File::open(temp)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("flushing {}", temp.display()))?;
    publish(temp, target)?;
    sync_dir(parent_dir(target))
}

/// Reads the whole regular file at `path`, refusing a symbolic link or a FIFO as
/// [`open_regular_nofollow`] does. `None` when the file is missing.
pub fn read_private_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(mut file) = open_regular_nofollow(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Opens `path` for reading, refusing a symbolic link and a non-regular file. `O_NOFOLLOW` makes a
/// link at `path` fail the open (ELOOP), and `O_NONBLOCK` keeps a FIFO from waiting for a writer.
/// The type is checked on the open descriptor, not on the path, so the file judged is the file read.
/// `None` when the file is missing.
pub fn open_regular_nofollow(path: &Path) -> io::Result<Option<File>> {
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    #[cfg(not(unix))]
    let opened = match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => Err(not_regular(path)),
        Ok(_) => OpenOptions::new().read(true).open(path),
        Err(e) => Err(e),
    };
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(not_regular(path));
    }
    Ok(Some(file))
}

/// The write renames over `path` and never opens it, so only the entry is checked (a link or a
/// non-regular file is refused). A file the owner cannot read is still replaced.
fn refuse_non_regular(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(not_regular(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a regular file", path.display()),
    )
}

fn replace(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
    flush: bool,
    private: bool,
) -> Result<DirFlush> {
    if private {
        refuse_non_regular(path).with_context(|| format!("checking {}", path.display()))?;
    }
    // A private write renames over `path` as given. Resolving a link here would send the rename to
    // the link's target, outside the directory the caller named.
    let target = if private {
        path.to_path_buf()
    } else {
        resolve_write_target(path).with_context(|| format!("resolving {}", path.display()))?
    };
    let parent = parent_dir(&target);
    if private {
        create_dir_all_private(parent)
    } else {
        fs::create_dir_all(parent)
    }
    .with_context(|| format!("creating {}", parent.display()))?;
    let temp = temp_path(&target);
    let result =
        write_temp(&temp, &target, write, flush, private).and_then(|()| publish(&temp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("writing {}", path.display()))?;
    Ok(DirFlush(flush.then_some(target)))
}

/// The file a write through `path` reaches: `path` itself unless its last component is a symlink.
/// A rename over a link would turn it into a regular file, so the whole chain is followed, also
/// when the file it names does not exist yet, and a link's target is returned as the real path (see
/// [`resolve_existing_prefix`]). A link loop is an error.
pub fn resolve_write_target(path: &Path) -> io::Result<PathBuf> {
    let is_link =
        |p: &Path| fs::symlink_metadata(p).is_ok_and(|meta| meta.file_type().is_symlink());
    if !is_link(path) {
        return Ok(path.to_path_buf());
    }
    let real = resolve_existing_prefix(&std::path::absolute(path)?);
    if is_link(&real) {
        return Err(io::Error::other(format!(
            "{}: too many levels of symbolic links",
            path.display()
        )));
    }
    Ok(real)
}

/// The directory a file lives in. A bare file name lives in the current directory.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()))
}

/// Creates `dir` and its missing parents owner-only (`0700` on every directory the call makes).
/// A directory already there is left as it is.
#[cfg(unix)]
pub fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)
}

#[cfg(not(unix))]
pub fn create_dir_all_private(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).create(dir)
}

/// Creates `dir` and its missing parents owner-only (`0700`), and sets `dir` itself to `0700` when
/// it already exists, so a folder an older build made `0755` is made private when next prepared.
/// A root or world-writable directory, such as `/tmp`, is left as it is.
#[cfg(unix)]
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    create_dir_all_private(dir)?;
    let meta = fs::metadata(dir)?;
    if dir.parent().is_some() && meta.permissions().mode() & 0o002 == 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).create(dir)
}

/// Copies the target's permissions onto the new temp file unless `private`, in which case the temp
/// file is created 0600. Lets `write` fill it, and flushes it when `flush` is set.
fn write_temp(
    temp: &Path,
    target: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
    flush: bool,
    private: bool,
) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(temp)
        .with_context(|| format!("creating {}", temp.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", temp.display()))?;
    }
    if !private && let Ok(meta) = fs::metadata(target) {
        file.set_permissions(meta.permissions())
            .with_context(|| format!("setting permissions on {}", temp.display()))?;
    }
    write(&mut file).with_context(|| format!("writing {}", temp.display()))?;
    if flush {
        file.sync_all()
            .with_context(|| format!("flushing {}", temp.display()))?;
    }
    Ok(())
}

/// Renames the temp file over the target. The rename survives a power loss only after its directory
/// is flushed.
fn publish(temp: &Path, target: &Path) -> Result<()> {
    fs::rename(temp, target)
        .with_context(|| format!("renaming {} over {}", temp.display(), target.display()))
}

#[cfg(unix)]
fn sync_dir(parent: &Path) -> Result<()> {
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("flushing {}", parent.display()))
}

/// Windows does not fsync a directory.
#[cfg(not(unix))]
fn sync_dir(_parent: &Path) -> Result<()> {
    Ok(())
}
