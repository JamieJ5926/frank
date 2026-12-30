//! The identity of the file object behind a path. Two identities are equal when they name the same
//! file object. A rename-over replacement changes `index` on both platforms, because the path now
//! names a different file object.

use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// The volume (`device`), the file within it (`index`: the inode on Unix, the 64-bit file index on
/// Windows), and the modification time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub device: u64,
    pub index: u64,
    pub modified: SystemTime,
}

/// Reads the identity of the file at `path`, following symlinks.
pub fn file_identity(path: &Path) -> io::Result<FileIdentity> {
    let meta = fs::metadata(path)?;
    let modified = meta.modified()?;
    #[cfg(unix)]
    let (device, index) = unix_ids(&meta);
    #[cfg(windows)]
    let (device, index) = windows_identity(&fs::File::open(path)?)?;
    Ok(FileIdentity {
        device,
        index,
        modified,
    })
}

/// Reads the identity of the open file `file`. Unlike `file_identity`, it names the file the handle
/// holds, so a rename-over of the path after the open does not change it.
pub fn open_identity(file: &fs::File) -> io::Result<FileIdentity> {
    let meta = file.metadata()?;
    let modified = meta.modified()?;
    #[cfg(unix)]
    let (device, index) = unix_ids(&meta);
    #[cfg(windows)]
    let (device, index) = windows_identity(file)?;
    Ok(FileIdentity {
        device,
        index,
        modified,
    })
}

#[cfg(unix)]
fn unix_ids(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(windows)]
fn windows_identity(file: &fs::File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the duration of the call, and `info` is a valid out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

