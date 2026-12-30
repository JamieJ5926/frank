use super::*;

/// Creates one entry's capture file and returns its path with the handle. The registry's directory
/// is created first, so the first job of a fresh process makes it.
/// It blocks on the file system, so it runs on the blocking pool.
pub(super) fn create_capture(dir: &Path, extension: &str, id: &str) -> Result<(PathBuf, File)> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .context("creating the job directory")?;
    let path = dir.join(format!("{id}-{}{extension}", random_hex()?));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating capture file {}", capture_name(&path)))?;
    Ok((path, file))
}
