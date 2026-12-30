//! Spill files: the one lifecycle every spill writer shares. This module owns the name, the modes,
//! the size cap and the sweep. `grep`, `find` and `ls` write their whole result through
//! `Spill::save_result`, under a random `frank-result-<hex>` name. `bash` creates its file through `SpillFiles`
//! and streams its own bytes. `read` resolves a handle from either source through
//! `Spill::handle_path`, and pages a `frank-result-<hex>` result through `Spill::page`.

use std::fs::{DirBuilder, File, OpenOptions, read_dir};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};

/// The spill settings a run's tools write and sweep spill files with. The crate that resolves the
/// bash settings builds it from them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillConfig {
    pub spill_dir: PathBuf,
    pub spill_file_prefix: String,
    pub spill_file_extension: String,
    pub spill_max_bytes: usize,
    pub spill_max_total_bytes: usize,
    pub spill_retain_secs: u64,
    pub spill_protect_secs: u64,
}
use frank_fmt::format::OMISSION_MARKER;
use frank_fmt::truncate::ToolLimits;

/// Where spill files go, how they are named and sized, and when old ones are swept.
#[derive(Clone)]
pub struct SpillFiles {
    dir: PathBuf,
    scratch: bool,
    prefix: String,
    extension: String,
    max_bytes: usize,
    max_total_bytes: usize,
    retain_secs: u64,
    protect_secs: u64,
}

/// The directory spill files are written to and `artifact://` handles are read from: `[bash]
/// spillDir` when it is set, else the agent scratch directory. Every writer of a handle uses this,
/// so a handle it prints is one `read` opens.
pub fn spill_dir(config: &SpillConfig, scratch_dir: &Path) -> PathBuf {
    if config.spill_dir.as_os_str().is_empty() {
        scratch_dir.to_path_buf()
    } else {
        config.spill_dir.clone()
    }
}

impl SpillFiles {
    pub fn new(config: &SpillConfig, scratch_dir: &Path) -> Self {
        let scratch = config.spill_dir.as_os_str().is_empty();
        Self {
            dir: spill_dir(config, scratch_dir),
            scratch,
            prefix: config.spill_file_prefix.clone(),
            extension: config.spill_file_extension.clone(),
            max_bytes: config.spill_max_bytes,
            max_total_bytes: config.spill_max_total_bytes,
            retain_secs: config.spill_retain_secs,
            protect_secs: config.spill_protect_secs,
        }
    }

    /// The spill directory, created first when it is the agent scratch directory.
    fn dir(&self) -> Result<&Path> {
        if self.scratch {
            create_scratch_dir(&self.dir)?;
        }
        Ok(&self.dir)
    }

    /// Creates a new spill file and returns its handle, its path and the open file.
    pub fn create(&self) -> Result<(String, PathBuf, File)> {
        let dir = self.dir()?;
        let handle = format!("{}-{}{}", self.prefix, random_hex()?, self.extension);
        let path = dir.join(&handle);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating spill file {handle}"))?;
        Ok((handle, path, file))
    }

    /// True when `name` is a spill file of this run or a persisted tool result: both live in the
    /// one directory and share its sweep and size cap.
    fn is_spill_name(&self, name: &str) -> bool {
        is_result_handle(name)
            || (name.starts_with(&self.prefix) && name.ends_with(&self.extension))
    }

    /// Removes old spill files. Only files named like spill files or
    /// like a persisted result (`frank-result-<hex>`) are considered. A file younger than `spillProtectSecs` is never removed, since a command may still
    /// be writing it. Past that age, a file goes when it is older than `spillRetainSecs`, or when the
    /// spill files would otherwise pass `spillMaxTotalBytes` with one more full-size spill. Oldest go
    /// first. The sweep is best effort: an entry that cannot be read or removed is skipped, so a
    /// sweep never fails the command that runs it.
    fn sweep(&self) {
        let Ok(entries) = read_dir(&self.dir) else {
            return;
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !self.is_spill_name(name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            files.push((modified, meta.len(), entry.path()));
        }
        files.sort_by_key(|(modified, _, _)| *modified);

        let now = SystemTime::now();
        let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
        let one_spill = self.max_bytes as u64;
        let max_total = self.max_total_bytes as u64;
        for (modified, len, path) in files {
            let age = now.duration_since(modified).unwrap_or_default().as_secs();
            if age < self.protect_secs {
                break;
            }
            let over_total = total.saturating_add(one_spill) > max_total;
            if age <= self.retain_secs && !over_total {
                break;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => continue,
            }
            total -= len;
        }
    }
}

/// Sweeps the spill directory `bash` and `scratch_dir` name. The daemon calls it on a timer, never
/// on a spill write, because the LocalSet thread must not walk the spill directory.
pub fn sweep_spills(config: &SpillConfig, scratch_dir: &Path) {
    SpillFiles::new(config, scratch_dir).sweep();
}

#[derive(Clone)]
pub struct Spill {
    enabled: bool,
    files: SpillFiles,
}

impl Spill {
    pub fn new(limits: &ToolLimits, config: &SpillConfig, scratch_dir: &Path) -> Self {
        Self {
            enabled: limits.spill_results,
            files: SpillFiles::new(config, scratch_dir),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Writes `text` as a persisted result under a fresh random frank-result-<hex> handle. The name
    /// is random, not a counter: the scratch directory outlives the process, so a counter that
    /// restarts at 1 names a file an older transcript still names. The file is created new,
    /// so no write replaces another result.
    pub fn save_result(&self, text: &str) -> Result<String> {
        let dir = self.files.dir()?;
        let handle = format!("{RESULT_HANDLE_PREFIX}{}", random_hex()?);
        let path = dir.join(&handle);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating spill file {handle}"))?;
        write_capped(&mut file, text, self.files.max_bytes)
            .with_context(|| format!("writing spill file {handle}"))?;
        Ok(handle)
    }

    /// The bytes `offset..` of the spill file `handle`, cut to at most `len` bytes and clamped to
    /// the end of the file. `None` when the handle names no spill file or the file is gone; an error
    /// when `offset` runs past the file.
    pub fn page(&self, handle: &str, offset: usize, len: usize) -> Result<Option<Vec<u8>>> {
        let Some(path) = self.handle_path(handle) else {
            return Ok(None);
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("reading spill file {handle}"));
            }
        };
        let size = file
            .metadata()
            .with_context(|| format!("reading spill file {handle}"))?
            .len() as usize;
        if offset > size {
            return Err(anyhow!(
                "page offset {offset} is past the end of {handle} ({size} bytes)"
            ));
        }
        let mut buf = vec![0; len.min(size - offset)];
        file.seek(SeekFrom::Start(offset as u64))
            .with_context(|| format!("reading spill file {handle}"))?;
        file.read_exact(&mut buf)
            .with_context(|| format!("reading spill file {handle}"))?;
        Ok(Some(buf))
    }

    /// The number of `page_len`-byte pages in the spill file `handle`. `None` as for `page`.
    pub fn page_count(&self, handle: &str, page_len: usize) -> Result<Option<usize>> {
        if page_len == 0 {
            return Err(anyhow!("page length must be positive"));
        }
        let Some(path) = self.handle_path(handle) else {
            return Ok(None);
        };
        match std::fs::metadata(&path) {
            Ok(meta) => Ok(Some((meta.len() as usize).div_ceil(page_len))),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading spill file {handle}")),
        }
    }

    pub fn handle_path(&self, path: &str) -> Option<PathBuf> {
        if is_result_handle(path) {
            return Some(self.files.dir.join(path));
        }
        let hex = path
            .strip_prefix(self.files.prefix.as_str())?
            .strip_prefix('-')?
            .strip_suffix(self.files.extension.as_str())?;
        let is_handle = !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
        is_handle.then(|| self.files.dir.join(path))
    }
}

pub fn artifact_url(handle: &str) -> String {
    format!("artifact://{handle}")
}

/// Writes `bytes` under `dir` as a `frank-result-<hex>` spill and returns the handle. The
/// directory is created at mode 0700 and the file at 0600, the same modes as `Spill::save_result`.
/// Callers print `artifact_url` of the handle, never the absolute path, so a copied session does
/// not store a machine path (rule 12).
pub fn save_bytes(dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    create_scratch_dir(dir).map_err(|error| std::io::Error::other(error.to_string()))?;
    let handle = format!(
        "{RESULT_HANDLE_PREFIX}{}",
        random_hex().map_err(|error| std::io::Error::other(error.to_string()))?
    );
    let path = dir.join(&handle);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(bytes)?;
    Ok(handle)
}

/// True when `path` names a spilled tool result, frank-result-<hex>, or one written before the random
/// names, frank-result-<n>: both are hex digits after the prefix.
pub fn is_result_handle(path: &str) -> bool {
    match path.strip_prefix(RESULT_HANDLE_PREFIX) {
        Some(hex) => !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
        None => false,
    }
}

const RESULT_HANDLE_PREFIX: &str = "frank-result-";

/// The bytes one page of a spilled tool result holds, the window `read` returns per `page`.
pub const RESULT_PAGE_BYTES: usize = 8 * 1024;

/// Writes `text` whole when it fits `max_bytes`. Otherwise writes its head, the omission marker,
/// then the newest bytes that still fit. The cut points move to character boundaries.
fn write_capped(file: &mut impl Write, text: &str, max_bytes: usize) -> std::io::Result<()> {
    if text.len() <= max_bytes {
        return file.write_all(text.as_bytes());
    }
    let room = max_bytes.saturating_sub(OMISSION_MARKER.len());
    let mut head_end = room / 2;
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - (room - head_end);
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    file.write_all(&text.as_bytes()[..head_end])?;
    file.write_all(OMISSION_MARKER.as_bytes())?;
    file.write_all(&text.as_bytes()[tail_start..])
}

/// Creates the agent scratch directory that holds spill files when `spillDir` is empty. Only
/// the user can read it.
fn create_scratch_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| "creating the spill directory".to_string())
}

pub fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("reading random bytes: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
